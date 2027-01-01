use crate::DataError;
use pm_domain::{CheckpointEvent, CheckpointOutcome, CHECKPOINT_TARGET};
use serde_json::json;
use sqlx::{
    postgres::{PgConnectOptions, PgPoolOptions},
    PgPool, Postgres, Transaction,
};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct PgPoolConfig {
    pub dsn: String,
    pub schema: Option<String>,
    pub max_connections: u32,
    pub read_max_connections: Option<u32>,
    pub min_connections: u32,
    pub acquire_timeout: Duration,
    pub idle_timeout: Option<Duration>,
    pub statement_timeout: Option<Duration>,
}

impl std::fmt::Debug for PgPoolConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never render the DSN: it may carry a password and `{:?}` is used in
        // logs/errors around the pool handle.
        f.debug_struct("PgPoolConfig")
            .field("dsn", &"<redacted>")
            .field("schema", &self.schema)
            .field("max_connections", &self.max_connections)
            .field("read_max_connections", &self.read_max_connections)
            .field("min_connections", &self.min_connections)
            .field("acquire_timeout", &self.acquire_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("statement_timeout", &self.statement_timeout)
            .finish()
    }
}

impl Default for PgPoolConfig {
    fn default() -> Self {
        Self {
            dsn: "postgresql:///proofmesh".into(),
            schema: None,
            max_connections: 8,
            read_max_connections: None,
            min_connections: 0,
            acquire_timeout: Duration::from_secs(5),
            idle_timeout: Some(Duration::from_secs(600)),
            statement_timeout: None,
        }
    }
}
impl PgPoolConfig {
    pub fn new(dsn: impl Into<String>) -> Self {
        Self {
            dsn: dsn.into(),
            ..Default::default()
        }
    }
    pub fn with_schema(mut self, schema: impl Into<String>) -> Self {
        self.schema = Some(schema.into());
        self
    }
    pub fn validate(&self) -> Result<(), DataError> {
        if let Some(name) = &self.schema {
            let mut chars = name.bytes();
            if name.len() > 63
                || !chars
                    .next()
                    .is_some_and(|c| c == b'_' || c.is_ascii_alphabetic())
                || !chars.all(|c| c == b'_' || c.is_ascii_alphanumeric())
            {
                return Err(DataError::Query(
                    "invalid PostgreSQL schema identifier".into(),
                ));
            }
        }
        if self.max_connections == 0 || self.min_connections > self.max_connections {
            return Err(DataError::Query("invalid pool size".into()));
        }
        if self.read_max_connections == Some(0) {
            return Err(DataError::Query("invalid read pool size".into()));
        }
        if let Some(timeout) = self.statement_timeout {
            if timeout.is_zero() {
                return Err(DataError::Query(
                    "statement timeout must be greater than zero; use None to inherit PostgreSQL default"
                        .into(),
                ));
            }
            if timeout.as_nanos().div_ceil(1_000_000) > i32::MAX as u128 {
                return Err(DataError::Query(
                    "statement timeout exceeds PostgreSQL millisecond range".into(),
                ));
            }
        }
        Ok(())
    }
    fn options(&self, isolated: bool) -> Result<(PgPoolOptions, PgConnectOptions), DataError> {
        self.options_with_pool_size(isolated, self.max_connections, self.min_connections)
    }
    fn options_with_pool_size(
        &self,
        isolated: bool,
        max_connections: u32,
        min_connections: u32,
    ) -> Result<(PgPoolOptions, PgConnectOptions), DataError> {
        self.validate()?;
        let schema = self.schema.as_ref().map(|s| {
            (
                s.clone(),
                if isolated {
                    format!("\"{s}\"")
                } else {
                    format!("\"{s}\", public")
                },
            )
        });
        let timeout = self
            .statement_timeout
            .map(|d| d.as_nanos().div_ceil(1_000_000).to_string());
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .min_connections(min_connections)
            .idle_timeout(self.idle_timeout)
            .acquire_timeout(self.acquire_timeout)
            // Opt in with RUST_LOG=sqlx::pool::acquire=debug. This records
            // checkout time independently of query time, without statement text.
            .acquire_time_level(log::LevelFilter::Debug)
            .after_connect(move |conn, _| {
                let (schema, timeout) = (schema.clone(), timeout.clone());
                Box::pin(async move {
                    if let Some((name, path)) = schema {
                        // PostgreSQL otherwise silently skips missing or inaccessible schemas.
                        let configured = sqlx::query_scalar::<_, String>(
                            "SELECT pg_catalog.set_config('search_path', $2, false)
                             FROM pg_catalog.pg_namespace
                             WHERE nspname = $1 AND pg_catalog.has_schema_privilege(oid, 'USAGE')",
                        )
                        .bind(&name)
                        .bind(path)
                        .fetch_optional(&mut *conn)
                        .await?;
                        if configured.is_none() {
                            return Err(sqlx::Error::Configuration(
                                format!("configured PostgreSQL schema {name:?} is missing or inaccessible")
                                    .into(),
                            ));
                        }
                    }
                    if let Some(timeout) = timeout {
                        sqlx::query("SELECT pg_catalog.set_config('statement_timeout', $1, false)")
                            .bind(timeout)
                            .execute(&mut *conn)
                            .await?;
                    }
                    Ok(())
                })
            });
        Ok((pool, self.dsn.parse()?))
    }
}

const READ_ONLY_BEGIN: &str = "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY";

fn emit_pool_init_checkpoint(config: &PgPoolConfig, mode: &str, elapsed_ms: f64, ok: bool) {
    if !tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        return;
    }
    let timeout_ms = config
        .statement_timeout
        .map(|d| d.as_nanos().div_ceil(1_000_000) as u64);
    let ev = CheckpointEvent::new("data", "pg_sre", "db.pool.init")
        .outcome(if ok {
            CheckpointOutcome::Ok
        } else {
            CheckpointOutcome::Error
        })
        .elapsed_ms(elapsed_ms)
        .anomaly_if(timeout_ms == Some(0), "statement_timeout_disabled")
        .detail_kv("mode", json!(mode))
        .detail_kv("schema", json!(config.schema))
        .detail_kv("max_connections", json!(config.max_connections))
        .detail_kv("read_max_connections", json!(config.read_max_connections))
        .detail_kv("min_connections", json!(config.min_connections))
        .detail_kv(
            "acquire_timeout_ms",
            json!(config.acquire_timeout.as_millis() as u64),
        )
        .detail_kv("statement_timeout_ms", json!(timeout_ms));
    tracing::info!(
        target: CHECKPOINT_TARGET,
        checkpoint_json = %ev.to_json_line()
    );
}

#[derive(Clone, Debug)]
pub struct PgPoolHandle {
    pool: PgPool,
    read_pool: Option<PgPool>,
    config: PgPoolConfig,
    isolated: bool,
}
impl PgPoolHandle {
    async fn connect_pools(
        config: &PgPoolConfig,
        isolated: bool,
    ) -> Result<(PgPool, Option<PgPool>), DataError> {
        let (pool, opts) = config.options(isolated)?;
        let read_options = config
            .read_max_connections
            .map(|max_connections| config.options_with_pool_size(isolated, max_connections, 0))
            .transpose()?;
        let pool = pool.connect_with(opts).await?;
        let read_pool = match read_options {
            Some((pool, opts)) => Some(pool.connect_with(opts).await?),
            None => None,
        };
        Ok((pool, read_pool))
    }
    pub async fn connect(config: &PgPoolConfig) -> Result<Self, DataError> {
        let started = Instant::now();
        let res = Self::connect_pools(config, false).await;
        emit_pool_init_checkpoint(
            config,
            "eager",
            started.elapsed().as_secs_f64() * 1000.0,
            res.is_ok(),
        );
        let (pool, read_pool) = res?;
        Ok(Self {
            pool,
            read_pool,
            config: config.clone(),
            isolated: false,
        })
    }
    /// An explicit tenant schema with no fallback to public for scheduled writes.
    pub async fn connect_isolated(config: &PgPoolConfig) -> Result<Self, DataError> {
        if config.schema.is_none() {
            return Err(DataError::Query("explicit schema required".into()));
        }
        let started = Instant::now();
        let res = Self::connect_pools(config, true).await;
        emit_pool_init_checkpoint(
            config,
            "isolated",
            started.elapsed().as_secs_f64() * 1000.0,
            res.is_ok(),
        );
        let (pool, read_pool) = res?;
        Ok(Self {
            pool,
            read_pool,
            config: config.clone(),
            isolated: true,
        })
    }
    pub fn connect_lazy(config: &PgPoolConfig) -> Result<Self, DataError> {
        let started = Instant::now();
        let (pool, opts) = config.options(false)?;
        let read_pool = config
            .read_max_connections
            .map(|max_connections| config.options_with_pool_size(false, max_connections, 0))
            .transpose()?;
        let handle = Self {
            pool: pool.connect_lazy_with(opts),
            read_pool: read_pool.map(|(pool, opts)| pool.connect_lazy_with(opts)),
            config: config.clone(),
            isolated: false,
        };
        emit_pool_init_checkpoint(
            config,
            "lazy",
            started.elapsed().as_secs_f64() * 1000.0,
            true,
        );
        Ok(handle)
    }
    /// A fresh connection outside the pool, configured like the pool's
    /// connections (schema search_path and statement timeout). Used for
    /// session-scoped advisory locks so the holder never borrows a second
    /// pool slot while the guarded work runs.
    pub async fn dedicated_connection(&self) -> Result<sqlx::PgConnection, DataError> {
        use sqlx::Connection;
        let mut conn = tokio::time::timeout(
            self.config.acquire_timeout,
            sqlx::PgConnection::connect(&self.config.dsn),
        )
        .await
        .map_err(|_| DataError::Query("PostgreSQL connection timed out".into()))??;
        if let Some(schema) = &self.config.schema {
            // Isolated pools must not fall back to public.
            let path = if self.isolated {
                format!("\"{schema}\"")
            } else {
                format!("\"{schema}\", public")
            };
            let configured = sqlx::query_scalar::<_, String>(
                "SELECT pg_catalog.set_config('search_path', $2, false)
                 FROM pg_catalog.pg_namespace
                 WHERE nspname = $1 AND pg_catalog.has_schema_privilege(oid, 'USAGE')",
            )
            .bind(schema)
            .bind(&path)
            .fetch_optional(&mut conn)
            .await?;
            if configured.is_none() {
                use sqlx::Connection;
                let _ = conn.close().await;
                return Err(DataError::Query(
                    "configured PostgreSQL schema is missing or inaccessible".into(),
                ));
            }
        }
        if let Some(timeout) = self.config.statement_timeout {
            let ms = timeout.as_nanos().div_ceil(1_000_000).to_string();
            sqlx::query("SELECT pg_catalog.set_config('statement_timeout', $1, false)")
                .bind(ms)
                .execute(&mut conn)
                .await?;
        }
        Ok(conn)
    }
    pub async fn health_check(&self) -> Result<(), DataError> {
        let mut tx = self
            .begin_transaction(&self.pool, Some(READ_ONLY_BEGIN))
            .await?;
        sqlx::query("SELECT 1").execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn begin_read_only(&self) -> Result<Transaction<'_, Postgres>, DataError> {
        self.begin_transaction(
            self.read_pool.as_ref().unwrap_or(&self.pool),
            Some(READ_ONLY_BEGIN),
        )
        .await
    }
    pub async fn begin_read_write(&self) -> Result<Transaction<'_, Postgres>, DataError> {
        self.begin_transaction(&self.pool, None).await
    }

    /// Use a fresh snapshot for each statement after waiting on a row lock,
    /// independently of the session default. Only this transaction is affected.
    pub(crate) async fn begin_read_committed_write(
        &self,
    ) -> Result<Transaction<'_, Postgres>, DataError> {
        self.begin_transaction(
            &self.pool,
            Some("BEGIN TRANSACTION ISOLATION LEVEL READ COMMITTED"),
        )
        .await
    }

    async fn begin_transaction(
        &self,
        pool: &PgPool,
        statement: Option<&'static str>,
    ) -> Result<Transaction<'static, Postgres>, DataError> {
        // Waiting for capacity remains cancellable. Only shield the BEGIN
        // round trip, never the query or the rest of the transaction.
        let conn = pool.acquire().await?;
        // In SQLx 0.8.6 a cancelled BEGIN may already have reached PostgreSQL
        // while the driver still records depth zero. Dropping it in that gap
        // can return a read-only transaction to the pool. Let the driver build
        // its transaction guard before dropping a cancelled caller's result.
        let begin = Transaction::begin(conn, statement.map(std::borrow::Cow::Borrowed));
        tokio::spawn(begin)
            .await
            .map_err(|_| DataError::Unavailable("database transaction start interrupted".into()))?
            .map_err(DataError::from)
    }
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
    pub fn read_pool(&self) -> Option<&PgPool> {
        self.read_pool.as_ref()
    }
    pub async fn close(&self) {
        self.pool.close().await;
        if let Some(read_pool) = &self.read_pool {
            read_pool.close().await;
        }
    }
}

#[cfg(test)]
mod tests;
