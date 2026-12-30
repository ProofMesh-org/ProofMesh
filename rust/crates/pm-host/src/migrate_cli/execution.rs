use std::time::{SystemTime, UNIX_EPOCH};

use pm_data::{load_schema_bundle, MigrationError, PgPoolConfig, PgPoolHandle};
use pm_domain::MigrationApplyReport;

use super::{CliCommand, MigrationConfig, MigrationFailure};

async fn connect_migration_pool(config: &PgPoolConfig) -> Result<PgPoolHandle, MigrationFailure> {
    let connect = if config.schema.is_some() {
        PgPoolHandle::connect_isolated(config).await
    } else {
        PgPoolHandle::connect(config).await
    };
    match connect {
        Ok(pool) => Ok(pool),
        Err(pm_data::DataError::Query(message) | pm_data::DataError::InvalidInput(message)) => Err(
            MigrationFailure::new(1, format!("migration configuration error: {message}")),
        ),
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

pub(super) async fn check_or_prepare(
    config: &MigrationConfig,
    command: CliCommand,
) -> Result<String, MigrationFailure> {
    let bundle = load_schema_bundle().map_err(failure_from_error)?;
    // Neither command can bootstrap a missing tenant or edit the ledger.
    let pool = connect_migration_pool(&config.pool).await?;
    let result = match command {
        CliCommand::CheckMigrations => {
            pm_data::migrate::check_schema_migrations(&pool, &bundle, config.lock_timeout_ms)
                .await
                .map(|()| "schema migrations: exact match".into())
        }
        CliCommand::PrepareLeaseIndex => {
            pm_data::migrate::prepare_lease_index(&pool, &bundle, config.lock_timeout_ms)
                .await
                .map(|()| "0043: nodes_leased_by_owner ready, migration ledger unchanged".into())
        }
        _ => unreachable!(),
    };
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
