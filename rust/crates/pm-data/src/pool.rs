use crate::DataError;
use sqlx::{
    postgres::{PgConnectOptions, PgPoolOptions},
    PgPool, Postgres, Transaction,
};
use std::time::Duration;

#[derive(Clone)]
pub struct PgPoolConfig {
    pub dsn: String,
    pub schema: Option<String>,
    pub max_connections: u32,
    pub min_connections: u32,
    pub acquire_timeout: Duration,
    pub idle_timeout: Option<Duration>,
    pub statement_timeout: Option<Duration>,
}

impl Default for PgPoolConfig {
    fn default() -> Self {
        Self {
            dsn: "postgresql:///proofmesh".into(),
            schema: None,
            max_connections: 8,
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
        if self
            .statement_timeout
            .is_some_and(|d| d.as_nanos().div_ceil(1_000_000) > i32::MAX as u128)
        {
            return Err(DataError::Query(
                "statement timeout exceeds PostgreSQL millisecond range".into(),
            ));
        }
        Ok(())
    }
    fn options(&self) -> Result<(PgPoolOptions, PgConnectOptions), DataError> {
        self.validate()?;
        let schema = self.schema.clone();
        let path = self.schema.as_ref().map(|s| format!("\"{s}\", public"));
        let timeout = self
            .statement_timeout
            .map(|d| d.as_nanos().div_ceil(1_000_000).to_string());
        let pool = PgPoolOptions::new()
            .max_connections(self.max_connections)
            .min_connections(self.min_connections)
            .idle_timeout(self.idle_timeout)
            .acquire_timeout(self.acquire_timeout)
            .after_connect(move |conn, _| {
                let (schema, path, timeout) = (schema.clone(), path.clone(), timeout.clone());
                Box::pin(async move {
                    // The schema name was validated above, so interpolating it as a
                    // quoted identifier is safe. The pool may open connections
                    // concurrently on first use; duplicate_schema/unique_violation
                    // normalize that race to "already exists".
                    if let Some(schema) = schema {
                        let sql = format!(
                            "DO $$ BEGIN CREATE SCHEMA IF NOT EXISTS \"{schema}\"; \
                             EXCEPTION WHEN duplicate_schema OR unique_violation THEN NULL; END $$"
                        );
                        sqlx::query(&sql).execute(&mut *conn).await?;
                    }
                    // set_config(..., false) is the bindable form of session-level SET.
                    for (setting, value) in [("search_path", path), ("statement_timeout", timeout)]
                    {
                        if let Some(value) = value {
                            sqlx::query("SELECT set_config($1, $2, false)")
                                .bind(setting)
                                .bind(value)
                                .execute(&mut *conn)
                                .await?;
                        }
                    }
                    Ok(())
                })
            });
        Ok((pool, self.dsn.parse()?))
    }
}

const READ_ONLY_BEGIN: &str = "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY";

#[derive(Clone, Debug)]
pub struct PgPoolHandle(PgPool);
impl PgPoolHandle {
    pub async fn connect(config: &PgPoolConfig) -> Result<Self, DataError> {
        let (pool, opts) = config.options()?;
        Ok(Self(pool.connect_with(opts).await?))
    }
    pub fn connect_lazy(config: &PgPoolConfig) -> Result<Self, DataError> {
        let (pool, opts) = config.options()?;
        Ok(Self(pool.connect_lazy_with(opts)))
    }
    pub async fn health_check(&self) -> Result<(), DataError> {
        let mut tx = self.begin_read_only().await?;
        sqlx::query("SELECT 1").execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn begin_read_only(&self) -> Result<Transaction<'_, Postgres>, DataError> {
        Ok(self.0.begin_with(READ_ONLY_BEGIN).await?)
    }
    pub async fn begin_read_write(&self) -> Result<Transaction<'_, Postgres>, DataError> {
        Ok(self.0.begin().await?)
    }
    pub fn pool(&self) -> &PgPool {
        &self.0
    }
    pub async fn close(&self) {
        self.0.close().await
    }
}
