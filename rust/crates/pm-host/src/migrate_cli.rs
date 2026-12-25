//! `pm-host --migrate` (alias `pm-host migrate`): one-shot PostgreSQL schema
//! migration entrypoint. `--check-migrations` verifies the release ledger read-only.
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

use pm_data::{load_schema_bundle, MigrationError, PgPoolConfig, PgPoolHandle};
use pm_domain::MigrationApplyReport;

use crate::config::{
    env_value, resolve_capabilities, resolve_pg_schema, DEFAULT_PG_MAX_CONNECTIONS,
};

/// Command selected by the process arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliCommand {
    Serve,
    Migrate,
    CheckMigrations,
}

pub(crate) const USAGE: &str = "usage: pm-host [--migrate|migrate|--check-migrations]";
const DEFAULT_MIGRATION_LOCK_TIMEOUT_MS: u32 = 5_000;
const MAX_MIGRATION_LOCK_TIMEOUT_MS: u32 = i32::MAX as u32;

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
            "--check-migrations" if command == CliCommand::Serve => {
                command = CliCommand::CheckMigrations;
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
    pub lock_timeout_ms: u32,
}

impl MigrationConfig {
    pub(crate) fn from_env() -> Result<Self, String> {
        Self::from_lookup(env_value)
    }

    pub(crate) fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        // Pre-switch deploy checks run --check-migrations / --migrate with the
        // Host environment loaded; reject retired or invalid route settings
        // before any DDL or ledger connection attempt.
        let _ = resolve_capabilities(&lookup)?;
        let lock_timeout_ms = match lookup("PROOFMESH_MIGRATION_LOCK_TIMEOUT_MS") {
            None => DEFAULT_MIGRATION_LOCK_TIMEOUT_MS,
            Some(raw) => parse_migration_lock_timeout_ms(&raw)?,
        };
        Ok(Self {
            pool: Self::pool_config(lookup)?,
            lock_timeout_ms,
        })
    }

    // Replay uses the same DSN and schema but never consumes migration settings.
    pub(crate) fn pool_config(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<PgPoolConfig, String> {
        let dsn = lookup("PROOFMESH_DATABASE_URL")
            .or_else(|| lookup("DATABASE_URL"))
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                "PROOFMESH_DATABASE_URL (or DATABASE_URL) is required for --migrate".to_string()
            })?;

        let mut pool = PgPoolConfig::new(&dsn);
        if let Some(schema) = resolve_pg_schema(&lookup)? {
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
        Ok(pool)
    }
}

fn parse_migration_lock_timeout_ms(raw: &str) -> Result<u32, String> {
    raw.trim().parse::<u32>().ok()
        .filter(|ms| (1..=MAX_MIGRATION_LOCK_TIMEOUT_MS).contains(ms))
        .ok_or_else(|| format!("PROOFMESH_MIGRATION_LOCK_TIMEOUT_MS must be in 1..={MAX_MIGRATION_LOCK_TIMEOUT_MS}"))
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

async fn check_migrations(config: &MigrationConfig) -> Result<(), MigrationFailure> {
    let bundle = load_schema_bundle().map_err(failure_from_error)?;
    // Never bootstrap a missing tenant or adopt a checksum during a live preflight.
    let pool = connect_migration_pool(&config.pool).await?;
    let result =
        pm_data::migrate::check_schema_migrations(&pool, &bundle, config.lock_timeout_ms).await;
    pool.close().await;
    result.map_err(failure_from_error)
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
        let ensure_result = pm_data::ensure_migration_schema_with_lock_timeout(
            &admin,
            schema,
            Some(config.lock_timeout_ms),
        )
        .await;
        admin.close().await;
        ensure_result.map_err(failure_from_error)?;
    }
    let pool = connect_migration_pool(&config.pool).await?;
    let result = pm_data::apply_schema_migrations_with_lock_timeout(
        &pool,
        &bundle,
        migration_timestamp(),
        Some(config.lock_timeout_ms),
    )
    .await;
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
pub(crate) async fn run_migration_from_env(check_only: bool) -> i32 {
    let config = match MigrationConfig::from_env() {
        Ok(config) => config,
        Err(message) => {
            eprintln!("configuration error: {message}");
            return 1;
        }
    };
    if check_only {
        return match check_migrations(&config).await {
            Ok(()) => {
                println!("schema migrations: exact match");
                0
            }
            Err(failure) => {
                eprintln!("{}", failure.message);
                failure.exit_code
            }
        };
    }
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
        assert_eq!(
            parse_args(args(&["--check-migrations"])),
            Ok(CliCommand::CheckMigrations)
        );
        assert!(parse_args(args(&["--check-migrations", "--migrate"])).is_err());
        assert!(parse_args(args(&["--migrate", "--check-migrations"])).is_err());
    }

    #[test]
    fn migration_schema_uses_current_key_and_rejects_legacy_keys() {
        let default_config = MigrationConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgresql:///proofmesh".into()),
            _ => None,
        })
        .expect("default schema config");
        assert_eq!(default_config.pool.schema, None);

        let current = MigrationConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgresql:///proofmesh".into()),
            "PROOFMESH_RUST_PG_SCHEMA" => Some(" tenant_rust ".into()),
            _ => None,
        })
        .expect("current schema config");
        assert_eq!(current.pool.schema.as_deref(), Some("tenant_rust"));

        for (key, value) in [
            ("PROOFMESH_DB_SCHEMA", "tenant_legacy"),
            ("PROOFMESH_DB_SCHEMA", ""),
        ] {
            let error = MigrationConfig::pool_config(|name| match name {
                "PROOFMESH_DATABASE_URL" => Some("postgresql:///proofmesh".into()),
                name if name == key => Some(value.into()),
                _ => None,
            })
            .expect_err("legacy PROOFMESH_DB_SCHEMA must fail even when alone or empty");
            assert!(error.contains("PROOFMESH_DB_SCHEMA"));
            assert!(error.contains("PROOFMESH_RUST_PG_SCHEMA"));
        }

        for legacy_value in ["tenant_legacy", "tenant_rust", ""] {
            let error = MigrationConfig::pool_config(|key| match key {
                "PROOFMESH_DATABASE_URL" => Some("postgresql:///proofmesh".into()),
                "PROOFMESH_RUST_PG_SCHEMA" => Some("tenant_rust".into()),
                "PROOFMESH_DB_SCHEMA" => Some(legacy_value.into()),
                _ => None,
            })
            .expect_err("PROOFMESH_DB_SCHEMA must fail even alongside the current key");
            assert!(error.contains("PROOFMESH_DB_SCHEMA"));
        }
    }

    #[test]
    fn migration_preflight_rejects_legacy_and_invalid_route_settings() {
        for (key, value) in [
            ("PROOFMESH_RUST_ROUTES", "health,runtime"),
            ("PROOFMESH_RUST_ROUTES", ""),
            ("PROOFMESH_RUST_TAKEOVER", "mcp"),
            ("PROOFMESH_RUST_TAKEOVER", ""),
        ] {
            for capabilities in [None, Some("core,projects")] {
                let error = MigrationConfig::from_lookup(|name| match name {
                    "PROOFMESH_DATABASE_URL" => Some("postgresql:///proofmesh".into()),
                    "PROOFMESH_CAPABILITIES" => capabilities.map(str::to_string),
                    name if name == key => Some(value.into()),
                    _ => None,
                })
                .err()
                .expect("legacy route variable must fail migration preflight");
                assert!(error.contains(key), "{error}");
                assert!(error.contains("PROOFMESH_CAPABILITIES"), "{error}");
            }
        }
        assert!(MigrationConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgresql:///proofmesh".into()),
            "PROOFMESH_CAPABILITIES" => Some("core,not-a-route".into()),
            _ => None,
        })
        .is_err());
    }

    #[test]
    fn migration_lock_timeout_defaults_and_accepts_postgres_range() {
        let config = MigrationConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgresql:///proofmesh".into()),
            _ => None,
        })
        .expect("default timeout config");
        assert_eq!(config.lock_timeout_ms, DEFAULT_MIGRATION_LOCK_TIMEOUT_MS);

        assert_eq!(parse_migration_lock_timeout_ms("1").unwrap(), 1);
        assert_eq!(
            parse_migration_lock_timeout_ms(&MAX_MIGRATION_LOCK_TIMEOUT_MS.to_string()).unwrap(),
            MAX_MIGRATION_LOCK_TIMEOUT_MS
        );
    }

    #[test]
    fn migration_lock_timeout_rejects_zero_overflow_and_non_integer() {
        for raw in ["0", "2147483648", "-1", "1.5", "abc", ""] {
            assert!(
                parse_migration_lock_timeout_ms(raw).is_err(),
                "unexpectedly accepted {raw:?}"
            );
        }
    }

    #[tokio::test]
    async fn migration_entrypoint_repairs_legacy_schema_before_startup() {
        let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
            eprintln!(
                "Skipping pm-host migration-entrypoint contract (PROOFMESH_DATABASE_URL unset)"
            );
            return;
        };
        let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
            .await
            .unwrap();
        let schema = crate::tests::create_test_schema(&admin, "pm_host_migrate").await;
        admin.close().await;

        let config = MigrationConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some(dsn.clone()),
            "PROOFMESH_RUST_PG_SCHEMA" => Some(schema.clone()),
            _ => None,
        })
        .expect("non-public schema config");
        let bundle = load_schema_bundle().expect("embedded migration bundle");
        let latest_version = bundle
            .migrations
            .last()
            .expect("migrations present")
            .version;
        let pool_config = config.pool.clone();
        let pool = PgPoolHandle::connect(&pool_config).await.unwrap();
        sqlx::raw_sql(&bundle.base_schema)
            .execute(pool.pool())
            .await
            .unwrap();
        sqlx::raw_sql(&bundle.migration_table_sql)
            .execute(pool.pool())
            .await
            .unwrap();
        sqlx::raw_sql(&bundle.migration_table_upgrade_sql)
            .execute(pool.pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO schema_migrations(version,name,applied_at,checksum) VALUES(0,'base-ddl',1.0,'')",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        for migration in &bundle.migrations[..5] {
            sqlx::raw_sql(&migration.sql)
                .execute(pool.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO schema_migrations(version,name,applied_at,checksum) VALUES($1,$2,1.0,$3)",
            )
            .bind(migration.version)
            .bind(&migration.name)
            .bind(&migration.checksum)
            .execute(pool.pool())
            .await
            .unwrap();
        }
        sqlx::query("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) VALUES('repair_task','Demo','True','[]','lean')")
            .execute(pool.pool()).await.unwrap();
        sqlx::query("INSERT INTO nodes(node_id,task_id,statement,imports,status,version,claimed_by,lease_epoch,lease_expires_at,model_id,model_family,harness,harness_version) VALUES('repair_node','repair_task','True','[]','LEASED',3,'agent:session',7,9999999999,'model-x','family-x','codex','v1')")
            .execute(pool.pool()).await.unwrap();
        sqlx::query("INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,proposer_member,child_specs,glue_proof,rationale,target_version,created_at) VALUES('repair_proposal','repair_task','repair_node','member','[]','by trivial','old version',2,1.0)")
            .execute(pool.pool()).await.unwrap();
        sqlx::query("INSERT INTO verifier_workers(worker_id,member_id,backend,last_heartbeat_at) VALUES('repair_worker','worker-owner','lean',1.0)")
            .execute(pool.pool()).await.unwrap();
        pool.close().await;

        let applied = run_migration(&config).await.unwrap_or_else(|failure| {
            panic!(
                "migration entrypoint failed ({}): {}",
                failure.exit_code, failure.message
            )
        });
        assert_eq!(
            applied.applied_versions,
            bundle.migrations[5..]
                .iter()
                .map(|m| m.version)
                .collect::<Vec<_>>()
        );
        assert_eq!(applied.highest_version, latest_version);

        let pool = PgPoolHandle::connect(&pool_config).await.unwrap();
        for table in [
            "verifier_workers",
            "verifier_worker_owners",
            "verification_jobs",
            "public_verification_jobs",
            "certificate_jobs",
            "module_build_jobs",
        ] {
            let exists: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
                .bind(table)
                .fetch_one(pool.pool())
                .await
                .unwrap();
            assert!(exists.is_none(), "migration 0026 must drop {table}");
        }
        let proposal_status: String = sqlx::query_scalar(
            "SELECT status FROM replan_proposals WHERE proposal_id='repair_proposal'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(proposal_status, "SUPERSEDED");
        let session_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM contribution_sessions WHERE node_id='repair_node' AND lease_epoch=7 AND outcome='ACTIVE'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(session_count, 1);
        pool.close().await;

        let again = run_migration(&config).await.unwrap();
        assert!(again.applied_versions.is_empty());
        assert_eq!(again.highest_version, latest_version);
        let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
            .await
            .unwrap();
        sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .execute(admin.pool())
            .await
            .unwrap();
        admin.close().await;
    }
}
