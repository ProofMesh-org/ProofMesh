//! `pm-host --migrate` (alias `pm-host migrate`): one-shot PostgreSQL schema
//! migration entrypoint.
//!
//! Normal `pm-host` startup never runs migrations; the deploy script invokes
//! this mode as an explicit pre-switch step. Exit codes are part of the
//! deploy contract:
//!
//! * `0` — migrations applied or already up to date;
//! * `2` — recorded migration drift (an applied migration was edited/renamed);
//! * `3` — database connection failure;
//! * `1` — any other SQL or configuration error.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pm_data::{
    apply_schema_migrations, load_schema_bundle, MigrationError, PgPoolConfig, PgPoolHandle,
};
use pm_domain::MigrationApplyReport;

use crate::config::DEFAULT_PG_MAX_CONNECTIONS;

/// Command selected by the process arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliCommand {
    Serve,
    Migrate,
}

pub(crate) const USAGE: &str = "usage: pm-host [--migrate|migrate]";

/// Parse `pm-host` arguments. The default (no arguments) is the server.
pub(crate) fn parse_args<I>(args: I) -> Result<CliCommand, String>
where
    I: IntoIterator<Item = String>,
{
    let mut command = CliCommand::Serve;
    let mut saw_argument = false;
    for argument in args {
        saw_argument = true;
        match argument.as_str() {
            "--migrate" | "migrate" if command == CliCommand::Serve => {
                command = CliCommand::Migrate;
            }
            _ => {
                return Err(format!("unknown argument {argument:?}"));
            }
        }
    }
    if !saw_argument {
        return Ok(CliCommand::Serve);
    }
    Ok(command)
}

/// Connection settings for the migration run.
#[derive(Clone)]
pub(crate) struct MigrationConfig {
    pub pool: PgPoolConfig,
}

impl MigrationConfig {
    pub(crate) fn from_env() -> Result<Self, String> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    pub(crate) fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let dsn = lookup("PROOFMESH_DATABASE_URL")
            .or_else(|| lookup("DATABASE_URL"))
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                "PROOFMESH_DATABASE_URL (or DATABASE_URL) is required for --migrate".to_string()
            })?;

        let mut pool = PgPoolConfig::new(&dsn);
        let rust_schema = lookup("PROOFMESH_RUST_PG_SCHEMA")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let legacy_schema = lookup("PROOFMESH_DB_SCHEMA")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        if let (Some(rust), Some(legacy)) = (&rust_schema, &legacy_schema) {
            if rust != legacy {
                return Err(format!(
                    "conflicting PostgreSQL schemas: PROOFMESH_RUST_PG_SCHEMA={rust:?} and PROOFMESH_DB_SCHEMA={legacy:?}"
                ));
            }
        }
        if let Some(schema) = rust_schema.or(legacy_schema) {
            pool = pool.with_schema(schema);
        }
        if let Some(raw) = lookup("PROOFMESH_RUST_PG_MAX_CONNECTIONS")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        {
            let value = raw.parse::<u32>().map_err(|error| {
                format!("invalid PROOFMESH_RUST_PG_MAX_CONNECTIONS {raw:?}: {error}")
            })?;
            pool.max_connections = value;
        } else {
            pool.max_connections = DEFAULT_PG_MAX_CONNECTIONS;
        }
        if let Some(raw) = lookup("PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        {
            let millis = raw.parse::<u64>().map_err(|error| {
                format!("invalid PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS {raw:?}: {error}")
            })?;
            pool.statement_timeout = Some(Duration::from_millis(millis));
        }
        pool.validate().map_err(|error| error.to_string())?;
        Ok(Self { pool })
    }
}

/// Failure carrying the process exit code required by the deploy contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MigrationFailure {
    pub exit_code: i32,
    pub message: String,
}

impl MigrationFailure {
    fn new(exit_code: i32, message: impl Into<String>) -> Self {
        Self {
            exit_code,
            message: message.into(),
        }
    }
}

async fn connect_migration_pool(config: &PgPoolConfig) -> Result<PgPoolHandle, MigrationFailure> {
    match PgPoolHandle::connect(config).await {
        Ok(pool) => Ok(pool),
        Err(pm_data::DataError::Query(message)) => Err(MigrationFailure::new(
            1,
            format!("migration configuration error: {message}"),
        )),
        Err(error) => Err(MigrationFailure::new(
            3,
            format!("database connection failed: {error}"),
        )),
    }
}

fn migration_timestamp() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn failure_from_error(error: MigrationError) -> MigrationFailure {
    let exit_code = match &error {
        MigrationError::Drift(_) => 2,
        MigrationError::Connect(_) => 3,
        MigrationError::Execute(_) | MigrationError::InvalidBundle(_) => 1,
    };
    // The error's Display text already carries the stable category prefix.
    MigrationFailure::new(exit_code, error.to_string())
}

/// Run the migration against `config`.
pub(crate) async fn run_migration(
    config: &MigrationConfig,
) -> Result<MigrationApplyReport, MigrationFailure> {
    let bundle = load_schema_bundle().map_err(failure_from_error)?;
    if let Some(schema) = config.pool.schema.as_deref() {
        // The ordinary configured pool correctly rejects missing schemas. Only
        // this explicit migration path may bootstrap one, through an unscoped
        // connection so the target schema is not required to exist yet.
        let mut admin_config = config.pool.clone();
        admin_config.schema = None;
        let admin = connect_migration_pool(&admin_config).await?;
        let ensure_result = pm_data::ensure_migration_schema(&admin, schema).await;
        admin.close().await;
        ensure_result.map_err(failure_from_error)?;
    }
    let pool = connect_migration_pool(&config.pool).await?;
    let result = apply_schema_migrations(&pool, &bundle, migration_timestamp()).await;
    pool.close().await;
    result.map_err(failure_from_error)
}

/// Human-readable one-line summary of a completed migration run.
pub(crate) fn format_report(report: &MigrationApplyReport) -> String {
    let mut summary = String::from("schema migrations: ");
    if report.applied_versions.is_empty() {
        summary.push_str("no-op");
    } else {
        let versions = report
            .applied_versions
            .iter()
            .map(i32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        summary.push_str(&format!("applied versions {versions}"));
    }
    if !report.adopted_versions.is_empty() {
        let versions = report
            .adopted_versions
            .iter()
            .map(i32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        summary.push_str(&format!("; adopted checksums for versions {versions}"));
    }
    summary.push_str(&format!("; highest version {}", report.highest_version));
    summary
}

/// Environment-driven entrypoint used by `main`; prints the summary/error and
/// returns the process exit code.
pub(crate) async fn run_migration_from_env() -> i32 {
    let config = match MigrationConfig::from_env() {
        Ok(config) => config,
        Err(message) => {
            eprintln!("configuration error: {message}");
            return 1;
        }
    };
    match run_migration(&config).await {
        Ok(report) => {
            println!("{}", format_report(&report));
            0
        }
        Err(failure) => {
            eprintln!("{}", failure.message);
            failure.exit_code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn parses_migrate_flag_and_alias() {
        assert_eq!(parse_args(args(&[])), Ok(CliCommand::Serve));
        assert_eq!(parse_args(args(&["--migrate"])), Ok(CliCommand::Migrate));
        assert_eq!(parse_args(args(&["migrate"])), Ok(CliCommand::Migrate));
    }

    #[test]
    fn migration_schema_matches_host_and_accepts_legacy_environment() {
        let config = MigrationConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgresql:///proofmesh".into()),
            "PROOFMESH_DB_SCHEMA" => Some("tenant_legacy".into()),
            _ => None,
        })
        .expect("legacy schema config");
        assert_eq!(config.pool.schema.as_deref(), Some("tenant_legacy"));

        let error = match MigrationConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgresql:///proofmesh".into()),
            "PROOFMESH_RUST_PG_SCHEMA" => Some("tenant_rust".into()),
            "PROOFMESH_DB_SCHEMA" => Some("tenant_legacy".into()),
            _ => None,
        }) {
            Ok(_) => panic!("conflicting schemas must fail"),
            Err(error) => error,
        };
        assert!(error.contains("conflicting PostgreSQL schemas"));
    }
}
