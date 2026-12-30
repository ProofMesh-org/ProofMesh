use super::{
    execute_error, lease_index, locked_session, validate_schema_bundle, MigrationError,
    PgPoolHandle, RecordedMigration, SchemaLock,
};
use pm_domain::{SchemaMigrationBundle, SchemaMigrationDefinition};
use sqlx::Connection;

pub(super) fn verify_recorded_checksum(
    migration: &SchemaMigrationDefinition,
    recorded: &RecordedMigration,
) -> Result<bool, MigrationError> {
    if recorded.checksum.is_empty() {
        // Recorded by a build without checksums: unknown, so adopt this
        // fingerprint without re-running anything.
        return Ok(true);
    }
    if recorded.checksum == migration.checksum {
        return Ok(false);
    }
    Err(MigrationError::Drift(format!(
        "schema_migrations version {} was applied as {:?} (checksum {}) but this build \
         defines it as {:?} (checksum {}). An applied migration must never be edited or \
         renamed: restore the released definition and add a new migration with a higher \
         version instead.",
        migration.version, recorded.name, recorded.checksum, migration.name, migration.checksum
    )))
}

pub(super) fn expected_ledger(
    bundle: &SchemaMigrationBundle,
) -> impl Iterator<Item = (i32, &String, &String)> {
    let base = &bundle.baseline;
    std::iter::once((base.version, &base.name, &base.checksum)).chain(
        bundle
            .migrations
            .iter()
            .map(|m| (m.version, &m.name, &m.checksum)),
    )
}

pub(super) async fn verify_ledger(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    bundle: &SchemaMigrationBundle,
) -> Result<(), MigrationError> {
    let actual: Vec<(i32, String, Option<String>)> =
        sqlx::query_as("SELECT version, name, checksum FROM schema_migrations ORDER BY version")
            .fetch_all(&mut **tx)
            .await
            .map_err(execute_error)?;
    if !actual
        .iter()
        .map(|(v, name, sum)| (*v, name, sum.as_ref()))
        .eq(expected_ledger(bundle).map(|(v, name, sum)| (v, name, Some(sum))))
    {
        return Err(MigrationError::Drift(
            "schema ledger does not match this release; review pending migrations before cutover"
                .into(),
        ));
    }
    Ok(())
}

/// Check the release ledger and the 0043 index without adopting checksums or running DDL.
/// Like the production receiver, require an exact match including baseline and future rows.
pub async fn check_schema_migrations(
    pool: &PgPoolHandle,
    bundle: &SchemaMigrationBundle,
    lock_timeout_ms: u32,
) -> Result<(), MigrationError> {
    validate_schema_bundle(bundle)?;
    let mut conn = locked_session(pool, SchemaLock::Check, Some(lock_timeout_ms)).await?;
    let mut tx = conn
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .map_err(execute_error)?;
    verify_ledger(&mut tx, bundle).await?;
    if lease_index::definition(bundle).is_some() {
        lease_index::verify(&mut tx).await?;
    }
    let points_outbox_recorded: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM schema_migrations WHERE version = $1)")
            .bind(super::points_outbox::VERSION)
            .fetch_one(&mut *tx)
            .await
            .map_err(execute_error)?;
    if points_outbox_recorded {
        super::points_outbox::verify(&mut tx).await?;
    }
    let evidence_recorded: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM schema_migrations WHERE version = $1)")
            .bind(super::points_outbox::EVIDENCE_VERSION)
            .fetch_one(&mut *tx)
            .await
            .map_err(execute_error)?;
    if evidence_recorded {
        super::points_outbox::verify_decomposition_evidence(&mut tx).await?;
    }
    let points_quote_features_recorded: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM schema_migrations WHERE version = $1)")
            .bind(super::points_quote_features::VERSION)
            .fetch_one(&mut *tx)
            .await
            .map_err(execute_error)?;
    if points_quote_features_recorded {
        super::points_quote_features::verify(&mut tx).await?;
    }
    tx.commit().await.map_err(execute_error)
}

/// Check the target before even creating or upgrading the ledger. Older ledgers
/// may lack a checksum column, so only inspect versions under the migration lock.
pub(super) async fn check_bootstrap_state(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    baseline: i32,
) -> Result<(), MigrationError> {
    // Include partitioned and foreign tables, views, materialized views and
    // sequences. An empty ledger's primary-key index is not a business object.
    let (has_ledger, has_other_relations): (bool, bool) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE c.relname = 'schema_migrations' AND c.relkind = 'r') > 0,
                count(*) FILTER (WHERE c.relname <> 'schema_migrations' OR c.relkind <> 'r') > 0
           FROM pg_catalog.pg_class c
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = current_schema() AND c.relkind IN ('r', 'p', 'f', 'v', 'm', 'S')",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(execute_error)?;
    let (has_history, has_baseline): (bool, bool) = if has_ledger {
        sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM schema_migrations),
                    EXISTS (SELECT 1 FROM schema_migrations WHERE version = $1)",
        )
        .bind(baseline)
        .fetch_one(&mut **tx)
        .await
        .map_err(execute_error)?
    } else {
        (false, false)
    };
    if !has_baseline && (has_history || has_other_relations) {
        return Err(MigrationError::Drift(format!(
            "schema_migrations baseline version {baseline} is missing in a non-empty schema. \
             Verify the restored ledger and schema objects before retrying."
        )));
    }
    Ok(())
}
