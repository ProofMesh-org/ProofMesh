use super::ledger::{check_bootstrap_state, verify_ledger, verify_recorded_checksum};
use super::{
    dev_0033, execute_error, lease_index, locked_session, points_outbox, points_quote_features,
    validate_schema_bundle, MigrationError, PgPoolHandle, RecordedMigration, SchemaLock,
};
use pm_domain::{MigrationApplyReport, SchemaMigrationBundle};
use sqlx::{Connection, Row};
use std::collections::BTreeMap;

/// Apply every migration this schema has not recorded yet.
///
/// The caller supplies the connection pool and the bundle (normally
/// [`load_schema_bundle`](super::load_schema_bundle)). `now` is the `applied_at` timestamp stamped on rows
/// written by this run, mirroring the Python migrator's injectable clock.
///
/// All ledger writes are atomic. The same schema lock serializes migrators
/// even across the optional, non-transactional index build.
pub async fn apply_schema_migrations(
    pool: &PgPoolHandle,
    bundle: &SchemaMigrationBundle,
    now: f64,
) -> Result<MigrationApplyReport, MigrationError> {
    apply_schema_migrations_with_lock_timeout(pool, bundle, now, None).await
}

/// Apply migrations while bounding time spent waiting for the schema advisory lock.
pub async fn apply_schema_migrations_with_lock_timeout(
    pool: &PgPoolHandle,
    bundle: &SchemaMigrationBundle,
    now: f64,
    lock_timeout_ms: Option<u32>,
) -> Result<MigrationApplyReport, MigrationError> {
    validate_schema_bundle(bundle)?;

    let mut conn = locked_session(pool, SchemaLock::Migrate, lock_timeout_ms).await?;
    let prepared = lease_index::prepare(&mut conn, bundle, false).await?;
    let points_quote_features_prepared = points_quote_features::prepare(&mut conn, bundle).await?;
    let mut tx = conn.begin().await.map_err(execute_error)?;

    check_bootstrap_state(&mut tx, bundle.baseline.version).await?;
    sqlx::raw_sql(&bundle.migration_table_sql)
        .execute(&mut *tx)
        .await
        .map_err(execute_error)?;
    sqlx::raw_sql(&bundle.migration_table_upgrade_sql)
        .execute(&mut *tx)
        .await
        .map_err(execute_error)?;

    let rows = sqlx::query(
        "SELECT version, name, COALESCE(checksum, '') AS checksum \
         FROM schema_migrations ORDER BY version",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(execute_error)?;
    let mut recorded: BTreeMap<i32, RecordedMigration> = BTreeMap::new();
    for row in &rows {
        recorded.insert(
            row.get::<i32, _>("version"),
            RecordedMigration {
                name: row.get::<String, _>("name"),
                checksum: row.get::<String, _>("checksum"),
            },
        );
    }

    let rekeyed = dev_0033::reconcile(&mut tx, bundle, &mut recorded).await?;

    let baseline_recorded = recorded.contains_key(&bundle.baseline.version);
    if !baseline_recorded {
        // Run historical base DDL only for fresh empty schemas; re-running it on
        // already-bootstrapped schemas would resurrect tables dropped by later
        // cutover migrations (e.g. migration 0026).
        sqlx::raw_sql(&bundle.base_schema)
            .execute(&mut *tx)
            .await
            .map_err(execute_error)?;
        sqlx::query(
            "INSERT INTO schema_migrations(version, name, applied_at, checksum) \
             VALUES($1, $2, $3, $4) ON CONFLICT(version) DO NOTHING",
        )
        .bind(bundle.baseline.version)
        .bind(&bundle.baseline.name)
        .bind(now)
        .bind(&bundle.baseline.checksum)
        .execute(&mut *tx)
        .await
        .map_err(execute_error)?;
        recorded.insert(
            bundle.baseline.version,
            RecordedMigration {
                name: bundle.baseline.name.clone(),
                checksum: bundle.baseline.checksum.clone(),
            },
        );
    }

    let mut applied_versions = Vec::new();
    let mut adopted_versions = Vec::new();
    for migration in &bundle.migrations {
        if let Some(existing) = recorded.get(&migration.version) {
            if verify_recorded_checksum(migration, existing)? {
                let updated = sqlx::query(
                    "UPDATE schema_migrations SET checksum=$1 \
                     WHERE version=$2 AND checksum=''",
                )
                .bind(&migration.checksum)
                .bind(migration.version)
                .execute(&mut *tx)
                .await
                .map_err(execute_error)?;
                if updated.rows_affected() == 1 {
                    adopted_versions.push(migration.version);
                }
                recorded.insert(
                    migration.version,
                    RecordedMigration {
                        name: migration.name.clone(),
                        checksum: migration.checksum.clone(),
                    },
                );
            }
            continue;
        }

        // Even CREATE INDEX IF NOT EXISTS takes a SHARE lock. Never run
        // that statement again on the prepared upgrade path.
        if !(prepared && migration.version == lease_index::VERSION)
            && !(points_quote_features_prepared
                && migration.version == points_quote_features::VERSION)
        {
            sqlx::raw_sql(&migration.sql)
                .execute(&mut *tx)
                .await
                .map_err(execute_error)?;
            // 0048 adopts live submissions with a deferred FK on nodes.
            // Validate those rows before later index DDL in this transaction,
            // then restore the FK's initially deferred mode.
            if migration.version == 48 && migration.name == "final-proof-lock" {
                sqlx::raw_sql(
                    "SET CONSTRAINTS nodes_verifying_job_id_fkey IMMEDIATE;
                     SET CONSTRAINTS nodes_verifying_job_id_fkey DEFERRED",
                )
                .execute(&mut *tx)
                .await
                .map_err(execute_error)?;
            }
            if migration.version == points_outbox::VERSION {
                points_outbox::verify(&mut tx).await?;
            }
            if migration.version == points_outbox::EVIDENCE_VERSION {
                points_outbox::verify_decomposition_evidence(&mut tx).await?;
            }
        }
        sqlx::query(
            "INSERT INTO schema_migrations(version, name, applied_at, checksum) \
             VALUES($1, $2, $3, $4) ON CONFLICT(version) DO NOTHING",
        )
        .bind(migration.version)
        .bind(&migration.name)
        .bind(now)
        .bind(&migration.checksum)
        .execute(&mut *tx)
        .await
        .map_err(execute_error)?;
        recorded.insert(
            migration.version,
            RecordedMigration {
                name: migration.name.clone(),
                checksum: migration.checksum.clone(),
            },
        );
        applied_versions.push(migration.version);
    }

    // Python re-runs the trigger DDL after applying migrations so a migration
    // that added a table also gets its triggers; a no-op run leaves them alone.
    if !applied_versions.is_empty() {
        sqlx::raw_sql(&bundle.triggers)
            .execute(&mut *tx)
            .await
            .map_err(execute_error)?;
    }

    if lease_index::definition(bundle).is_some() {
        lease_index::verify(&mut tx).await?;
    }
    if recorded.contains_key(&points_outbox::VERSION) {
        points_outbox::verify(&mut tx).await?;
    }
    if recorded.contains_key(&points_outbox::EVIDENCE_VERSION) {
        points_outbox::verify_decomposition_evidence(&mut tx).await?;
    }
    if recorded.contains_key(&points_quote_features::VERSION) {
        points_quote_features::verify(&mut tx).await?;
    }

    if rekeyed {
        // Commit the legacy transition only with a complete canonical ledger.
        verify_ledger(&mut tx, bundle).await?;
    }

    let highest_version: i32 =
        sqlx::query_scalar("SELECT COALESCE(MAX(version), $1) FROM schema_migrations")
            .bind(bundle.baseline.version)
            .fetch_one(&mut *tx)
            .await
            .map_err(execute_error)?;

    tx.commit().await.map_err(execute_error)?;

    Ok(MigrationApplyReport {
        applied_versions,
        adopted_versions,
        highest_version,
        baseline_recorded,
    })
}
