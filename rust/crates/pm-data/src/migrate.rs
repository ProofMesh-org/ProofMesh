//! Embedded PostgreSQL schema migration engine for the Rust Host.
//!
//! `pm-schema-bundle` exports the versioned SQL schema and ordered
//! migrations into `schema_bundle.json`; this module embeds that file with
//! `include_str!` and applies it with the same semantics as
//! `proofmesh.migrations.apply_pending`:
//!
//! * one transaction for ordinary DDL and all ledger writes;
//! * a schema advisory lock held across online index preparation and that transaction;
//! * historical base DDL only for a fresh schema with no migration history;
//! * an ordered pass over the migration list: missing versions run, recorded
//!   versions are verified, and an empty recorded checksum is adopted in place;
//! * an interrupted 0043 upgrade may leave an unrecorded index for the next retry.

mod apply;
mod bundle;
mod dev_0033;
mod lease_index;
mod ledger;
mod points_outbox;
mod points_quote_features;
mod session;
#[cfg(test)]
mod tests;

pub use apply::{apply_schema_migrations, apply_schema_migrations_with_lock_timeout};
pub use bundle::{
    embedded_schema_bundle, load_schema_bundle, migration_checksum, SCHEMA_BUNDLE_FORMAT,
};
pub use ledger::check_schema_migrations;

use crate::pool::{PgPoolConfig, PgPoolHandle};
use bundle::validate_schema_bundle;
use ledger::expected_ledger;
use pm_domain::SchemaMigrationBundle;
use session::{locked_session, SchemaLock};
use sqlx::Connection;
use thiserror::Error;

/// Errors surfaced by the schema migration path.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MigrationError {
    /// Migration history is incomplete or disagrees with this build.
    #[error("schema migration drift: {0}")]
    Drift(String),
    /// The database could not be reached.
    #[error("database connection failed: {0}")]
    Connect(String),
    /// The migration transaction failed to execute.
    #[error("schema migration failed: {0}")]
    Execute(String),
    /// The embedded or supplied bundle is malformed.
    #[error("invalid schema bundle: {0}")]
    InvalidBundle(String),
}

/// One verified row from `schema_migrations`.
struct RecordedMigration {
    name: String,
    checksum: String,
}

fn execute_error(error: sqlx::Error) -> MigrationError {
    MigrationError::Execute(error.to_string())
}

/// Ensure a target schema exists for the explicit migration entrypoint.
///
/// This intentionally avoids `CREATE SCHEMA IF NOT EXISTS`: PostgreSQL checks
/// database-level CREATE privilege for that statement even when the schema is
/// already present. Ordinary pool initialization never calls this helper.
pub async fn ensure_migration_schema(
    admin: &PgPoolHandle,
    schema: &str,
) -> Result<(), MigrationError> {
    ensure_migration_schema_with_lock_timeout(admin, schema, None).await
}

/// Bootstrap a target schema while bounding the migration advisory-lock wait.
pub async fn ensure_migration_schema_with_lock_timeout(
    admin: &PgPoolHandle,
    schema: &str,
    lock_timeout_ms: Option<u32>,
) -> Result<(), MigrationError> {
    PgPoolConfig::default()
        .with_schema(schema)
        .validate()
        .map_err(|error| MigrationError::InvalidBundle(error.to_string()))?;

    let mut conn = locked_session(admin, SchemaLock::Bootstrap(schema), lock_timeout_ms).await?;
    let mut tx = conn.begin().await.map_err(execute_error)?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = $1)",
    )
    .bind(schema)
    .fetch_one(&mut *tx)
    .await
    .map_err(execute_error)?;
    if !exists {
        // The identifier is validated using the same PostgreSQL identifier
        // rules as PgPoolConfig before interpolation into DDL.
        sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
            .execute(&mut *tx)
            .await
            .map_err(execute_error)?;
    }
    tx.commit().await.map_err(execute_error)
}

/// Prepare only the 0043 index on a verified 0042 schema, without recording
/// any migrations. The normal migration must still run before cutover.
pub async fn prepare_lease_index(
    pool: &PgPoolHandle,
    bundle: &SchemaMigrationBundle,
    lock_timeout_ms: u32,
) -> Result<(), MigrationError> {
    validate_schema_bundle(bundle)?;
    let mut conn = locked_session(pool, SchemaLock::Migrate, Some(lock_timeout_ms)).await?;
    lease_index::prepare(&mut conn, bundle, true).await?;
    Ok(())
}
