//! `pm-host --migrate` (alias `pm-host migrate`): one-shot PostgreSQL schema
//! migration entrypoint. `--check-migrations` verifies the release ledger read-only.
//!
//! `--prepare-lease-index` builds only the 0043 index before a migration window.
//! Normal `pm-host` startup never runs migrations; the deploy script invokes
//! this mode as an explicit pre-switch step. Exit codes are part of the
//! deploy contract:
//!
//! * `0` — migrations applied or already up to date;
//! * `2` — recorded migration drift (an applied migration was edited/renamed);
//! * `3` — database connection failure;
//! * `1` — any other SQL or configuration error.

mod execution;
#[cfg(test)]
mod tests;

use execution::check_or_prepare;
pub(crate) use execution::run_migration;
use pm_data::PgPoolConfig;
use pm_domain::MigrationApplyReport;

use crate::config::pg::PgEnvConfig;

/// Command selected by the process arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliCommand {
    Serve,
    Migrate,
    CheckMigrations,
    PrepareLeaseIndex,
}

pub(crate) const USAGE: &str =
    "usage: pm-host [--migrate|migrate|--check-migrations|--prepare-lease-index]";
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
            "--prepare-lease-index" if command == CliCommand::Serve => {
                command = CliCommand::PrepareLeaseIndex;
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
        Self::from_lookup(crate::config::env_var)
    }

    pub(crate) fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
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
        PgEnvConfig::from_lookup(lookup)?.into_pool_config("--migrate")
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
pub(crate) async fn run_migration_from_env(command: CliCommand) -> i32 {
    let config = match MigrationConfig::from_env() {
        Ok(config) => config,
        Err(message) => {
            eprintln!("configuration error: {message}");
            return 1;
        }
    };
    let result = match command {
        CliCommand::CheckMigrations | CliCommand::PrepareLeaseIndex => {
            check_or_prepare(&config, command).await
        }
        CliCommand::Migrate => run_migration(&config)
            .await
            .map(|report| format_report(&report)),
        CliCommand::Serve => unreachable!(),
    };
    match result {
        Ok(message) => {
            println!("{message}");
            0
        }
        Err(failure) => {
            eprintln!("{}", failure.message);
            failure.exit_code
        }
    }
}
