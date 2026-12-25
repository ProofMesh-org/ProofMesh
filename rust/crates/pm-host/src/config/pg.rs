//! Consolidated PostgreSQL environment parsing for `pm-host` (`C-050`).
//!
//! Shared across server startup (`HostConfig`) and `--migrate` / `--check-migrations`
//! (`MigrationConfig`) so all entrypoints enforce the
//! same DSN fallback, schema conflict, pool-size, and `statement_timeout` rules.

use std::time::Duration;

use pm_data::PgPoolConfig;

use super::DEFAULT_PG_MAX_CONNECTIONS;

/// Normalized PostgreSQL settings parsed from environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PgEnvConfig {
    pub database_url: Option<String>,
    pub schema: Option<String>,
    pub max_connections: u32,
    pub read_max_connections: Option<u32>,
    pub statement_timeout: Option<Duration>,
}

fn nonempty(lookup: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    lookup(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

impl PgEnvConfig {
    pub(crate) fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let primary_dsn = nonempty(&lookup, "PROOFMESH_DATABASE_URL");
        let legacy_dsn = nonempty(&lookup, "DATABASE_URL");
        if let (Some(primary), Some(legacy)) = (&primary_dsn, &legacy_dsn) {
            if primary != legacy {
                return Err(
                    "conflicting PostgreSQL URLs: PROOFMESH_DATABASE_URL and DATABASE_URL are both set with different values"
                        .into(),
                );
            }
        }
        if primary_dsn.is_none() && legacy_dsn.is_some() {
            tracing::warn!(
                "DATABASE_URL is a fallback; prefer PROOFMESH_DATABASE_URL \
                 (see docs/HOST_CONFIG_REFERENCE.md)"
            );
        }
        let database_url = primary_dsn.or(legacy_dsn);

        let rust_schema = nonempty(&lookup, "PROOFMESH_RUST_PG_SCHEMA");
        let legacy_schema = nonempty(&lookup, "PROOFMESH_DB_SCHEMA");
        if let (Some(rust), Some(legacy)) = (&rust_schema, &legacy_schema) {
            if rust != legacy {
                return Err(format!(
                    "conflicting PostgreSQL schemas: PROOFMESH_RUST_PG_SCHEMA={rust:?} and PROOFMESH_DB_SCHEMA={legacy:?}"
                ));
            }
        }
        if rust_schema.is_none() && legacy_schema.is_some() {
            tracing::warn!(
                "PROOFMESH_DB_SCHEMA is deprecated; migrate to PROOFMESH_RUST_PG_SCHEMA \
                 (see docs/HOST_CONFIG_REFERENCE.md)"
            );
        }
        let schema = rust_schema.or(legacy_schema);

        let max_connections = match nonempty(&lookup, "PROOFMESH_RUST_PG_MAX_CONNECTIONS") {
            Some(raw) => raw.parse::<u32>().map_err(|error| {
                format!("invalid PROOFMESH_RUST_PG_MAX_CONNECTIONS {raw:?}: {error}")
            })?,
            None => DEFAULT_PG_MAX_CONNECTIONS,
        };
        if max_connections == 0 {
            return Err("PROOFMESH_RUST_PG_MAX_CONNECTIONS must be positive".into());
        }

        let read_max_connections = match nonempty(&lookup, "PROOFMESH_RUST_PG_READ_MAX_CONNECTIONS")
        {
            Some(raw) => {
                let value = raw.parse::<u32>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_PG_READ_MAX_CONNECTIONS {raw:?}: {error}")
                })?;
                if value == 0 {
                    None
                } else if !(1..=64).contains(&value) {
                    return Err(format!(
                        "PROOFMESH_RUST_PG_READ_MAX_CONNECTIONS {raw:?} must be between 1 and 64, or 0 to share the primary pool"
                    ));
                } else {
                    Some(value)
                }
            }
            None => None,
        };

        let statement_timeout = match nonempty(&lookup, "PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS") {
            Some(raw) => {
                let millis = raw.parse::<u64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS {raw:?}: {error}")
                })?;
                if millis == 0 {
                    // `0` keeps the PostgreSQL server default rather than
                    // emitting `statement_timeout = 0` (`statement_timeout_disabled`).
                    None
                } else if millis > i32::MAX as u64 {
                    return Err(format!(
                        "PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS {raw:?} exceeds PostgreSQL millisecond range (max {})",
                        i32::MAX
                    ));
                } else {
                    Some(Duration::from_millis(millis))
                }
            }
            None => None,
        };

        Ok(Self {
            database_url,
            schema,
            max_connections,
            read_max_connections,
            statement_timeout,
        })
    }

    pub(crate) fn into_pool_config(self, ctx: &str) -> Result<PgPoolConfig, String> {
        let dsn = self.database_url.ok_or_else(|| {
            format!("PROOFMESH_DATABASE_URL (or DATABASE_URL) is required for {ctx}")
        })?;
        let mut pool = PgPoolConfig::new(dsn);
        if let Some(schema) = self.schema {
            pool = pool.with_schema(schema);
        }
        pool.max_connections = self.max_connections;
        pool.statement_timeout = self.statement_timeout;
        pool.validate().map_err(|error| error.to_string())?;
        Ok(pool)
    }
}
