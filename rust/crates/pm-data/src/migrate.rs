//! Embedded PostgreSQL schema migration engine for the Rust Host.
//!
//! `pm-schema-bundle` exports the versioned SQL schema and ordered
//! migrations into `schema_bundle.json`; this module embeds that file with
//! `include_str!` and applies it with the same semantics as
//! `proofmesh.migrations.apply_pending`:
//!
//! * one transaction;
//! * a schema-scoped advisory lock (`pg_advisory_xact_lock(hashtext(current_schema()))`);
//! * historical base DDL only for a fresh schema with no migration history;
//! * an ordered pass over the migration list: missing versions run, recorded
//!   versions are verified, and an empty recorded checksum is adopted in place;
//! * all-or-nothing: any failure rolls the whole attempt back.

mod dev_0033;

use std::collections::BTreeMap;

use pm_domain::{
    MigrationApplyReport, SchemaMigrationBundle, SchemaMigrationDefinition,
    SCHEMA_MIGRATION_BASELINE_CHECKSUM, SCHEMA_MIGRATION_BASELINE_NAME,
    SCHEMA_MIGRATION_BASELINE_VERSION,
};
use sha2::{Digest, Sha256};
use sqlx::Row;
use thiserror::Error;

use crate::pool::{PgPoolConfig, PgPoolHandle};

/// Format version understood by this build.
pub const SCHEMA_BUNDLE_FORMAT: u32 = 1;

/// The committed JSON bundle generated from the ordered SQL manifest.
const SCHEMA_BUNDLE_JSON: &str = include_str!("schema_bundle.json");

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

/// Raw JSON of the schema bundle compiled into this binary.
pub fn embedded_schema_bundle() -> &'static str {
    SCHEMA_BUNDLE_JSON
}

/// Parse and validate the embedded schema bundle.
pub fn load_schema_bundle() -> Result<SchemaMigrationBundle, MigrationError> {
    let bundle: SchemaMigrationBundle = serde_json::from_str(SCHEMA_BUNDLE_JSON)
        .map_err(|error| MigrationError::InvalidBundle(error.to_string()))?;
    validate_schema_bundle(&bundle)?;
    Ok(bundle)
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

    let mut tx = admin.pool().begin().await.map_err(execute_error)?;
    if let Some(timeout_ms) = lock_timeout_ms {
        set_local_lock_timeout(&mut tx, timeout_ms).await?;
    }
    sqlx::query("SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtext($1))")
        .bind(schema)
        .execute(&mut *tx)
        .await
        .map_err(execute_error)?;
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

async fn set_local_lock_timeout(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    timeout_ms: u32,
) -> Result<(), MigrationError> {
    sqlx::query("SELECT pg_catalog.set_config('lock_timeout', $1, true)")
        .bind(format!("{timeout_ms}ms"))
        .execute(&mut **tx)
        .await
        .map_err(execute_error)?;
    Ok(())
}

/// Python-compatible migration fingerprint: `sha256(name + "\0" + sql)`.
pub fn migration_checksum(name: &str, sql: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(name.as_bytes());
    hasher.update([0u8]);
    hasher.update(sql.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn validate_schema_bundle(bundle: &SchemaMigrationBundle) -> Result<(), MigrationError> {
    if bundle.format != SCHEMA_BUNDLE_FORMAT {
        return Err(MigrationError::InvalidBundle(format!(
            "unsupported format {} (expected {SCHEMA_BUNDLE_FORMAT})",
            bundle.format
        )));
    }
    for (field, value) in [
        ("base_schema", bundle.base_schema.as_str()),
        ("triggers", bundle.triggers.as_str()),
        ("migration_table_sql", bundle.migration_table_sql.as_str()),
        (
            "migration_table_upgrade_sql",
            bundle.migration_table_upgrade_sql.as_str(),
        ),
    ] {
        if value.trim().is_empty() {
            return Err(MigrationError::InvalidBundle(format!("{field} is empty")));
        }
    }
    if bundle.baseline.version != SCHEMA_MIGRATION_BASELINE_VERSION
        || bundle.baseline.name != SCHEMA_MIGRATION_BASELINE_NAME
        || bundle.baseline.checksum != SCHEMA_MIGRATION_BASELINE_CHECKSUM
    {
        return Err(MigrationError::InvalidBundle(format!(
            "baseline must be ({SCHEMA_MIGRATION_BASELINE_VERSION}, \
             {SCHEMA_MIGRATION_BASELINE_NAME:?}, {SCHEMA_MIGRATION_BASELINE_CHECKSUM:?}), got \
             ({}, {:?}, {:?})",
            bundle.baseline.version, bundle.baseline.name, bundle.baseline.checksum
        )));
    }
    let mut previous = bundle.baseline.version;
    for migration in &bundle.migrations {
        if migration.version <= previous {
            return Err(MigrationError::InvalidBundle(format!(
                "migration versions must be strictly increasing after {previous}: got {} ({:?})",
                migration.version, migration.name
            )));
        }
        if migration.name.trim().is_empty() {
            return Err(MigrationError::InvalidBundle(format!(
                "migration {} needs a non-empty name",
                migration.version
            )));
        }
        if migration.sql.trim().is_empty() {
            return Err(MigrationError::InvalidBundle(format!(
                "migration {} ({:?}) has no SQL",
                migration.version, migration.name
            )));
        }
        let expected = migration_checksum(&migration.name, &migration.sql);
        if migration.checksum != expected {
            return Err(MigrationError::InvalidBundle(format!(
                "migration {} ({:?}) checksum {} does not match its name/sql ({expected})",
                migration.version, migration.name, migration.checksum
            )));
        }
        previous = migration.version;
    }
    Ok(())
}

/// One verified row from `schema_migrations`.
struct RecordedMigration {
    name: String,
    checksum: String,
}

fn verify_recorded_checksum(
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

fn execute_error(error: sqlx::Error) -> MigrationError {
    MigrationError::Execute(error.to_string())
}

fn expected_ledger(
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

async fn verify_ledger(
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

/// Check the release ledger without creating a schema, adopting checksums or running DDL.
/// Like the production receiver, require an exact match including baseline and future rows.
pub async fn check_schema_migrations(
    pool: &PgPoolHandle,
    bundle: &SchemaMigrationBundle,
    lock_timeout_ms: u32,
) -> Result<(), MigrationError> {
    validate_schema_bundle(bundle)?;
    let mut tx = pool
        .begin_read_only()
        .await
        .map_err(|error| MigrationError::Connect(error.to_string()))?;
    // Normal read transactions use REPEATABLE READ. A preflight needs a new
    // snapshot for the ledger SELECT after waiting for any active migrator.
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .execute(&mut *tx)
        .await
        .map_err(execute_error)?;
    set_local_lock_timeout(&mut tx, lock_timeout_ms).await?;
    // Scope lookup to the schema being locked. An empty tenant must not
    // borrow public.schema_migrations via a connection's fallback path.
    sqlx::query("SELECT pg_catalog.set_config('search_path', pg_catalog.quote_ident(current_schema()), true)")
        .execute(&mut *tx)
        .await
        .map_err(execute_error)?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtext(current_schema()))")
        .execute(&mut *tx)
        .await
        .map_err(execute_error)?;
    verify_ledger(&mut tx, bundle).await?;
    tx.commit().await.map_err(execute_error)
}

/// Check the target before even creating or upgrading the ledger. Older ledgers
/// may lack a checksum column, so only inspect versions under the migration lock.
async fn check_bootstrap_state(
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

/// Apply every migration this schema has not recorded yet.
///
/// The caller supplies the connection pool and the bundle (normally
/// [`load_schema_bundle`]). `now` is the `applied_at` timestamp stamped on rows
/// written by this run, mirroring the Python migrator's injectable clock.
///
/// The whole attempt runs in one transaction under the same schema-scoped
/// advisory lock as the Python Host, so two concurrent migrators serialize and
/// the second one observes the first one's rows.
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

    let mut tx = pool
        .begin_read_write()
        .await
        .map_err(|error| MigrationError::Connect(error.to_string()))?;

    if let Some(timeout_ms) = lock_timeout_ms {
        set_local_lock_timeout(&mut tx, timeout_ms).await?;
    }

    // Isolate `search_path` to the active schema for this transaction so an
    // empty tenant schema can never fall back to `public.schema_migrations`.
    let active_schema: Option<String> = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(&mut *tx)
        .await
        .map_err(execute_error)?;
    let Some(active_schema) = active_schema else {
        return Err(MigrationError::Execute(
            "PostgreSQL session has no active current_schema()".into(),
        ));
    };
    sqlx::query("SELECT pg_catalog.set_config('search_path', pg_catalog.quote_ident($1), true)")
        .bind(&active_schema)
        .execute(&mut *tx)
        .await
        .map_err(execute_error)?;

    sqlx::query("SELECT pg_advisory_xact_lock(hashtext(current_schema()))")
        .execute(&mut *tx)
        .await
        .map_err(execute_error)?;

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

        sqlx::raw_sql(&migration.sql)
            .execute(&mut *tx)
            .await
            .map_err(execute_error)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_bundle() -> SchemaMigrationBundle {
        load_schema_bundle().expect("embedded schema bundle")
    }

    #[test]
    fn embedded_bundle_is_valid_and_complete() {
        let bundle = sample_bundle();
        assert_eq!(bundle.format, SCHEMA_BUNDLE_FORMAT);
        assert_eq!(
            (
                bundle.baseline.version,
                bundle.baseline.name.as_str(),
                bundle.baseline.checksum.as_str()
            ),
            (0, "base-ddl", "")
        );
        // v3.0.0 fingerprints pin both the original migration names and SQL bytes.
        // Later releases may append entries while preserving this prefix.
        let released = &bundle.migrations[..7];
        assert_eq!(
            released
                .iter()
                .map(|m| (m.version, m.checksum.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (
                    1,
                    "6ea1edd503333d8e8599af50e66f702c3c440377dc35ebd5927cc356e2f2c9d1"
                ),
                (
                    2,
                    "aaa7d883203e7eedccb98d3a3177defa535d5532aec86a8a3a3967aeed38467c"
                ),
                (
                    3,
                    "d3196203fb87b9825133d7c4f0b1a434a80b2fe84400778f13df78bd418959d8"
                ),
                (
                    4,
                    "a459d6d7cd83eaf5cc2a8d9a4ccb9ba4c7926925f94276d1bd3b129da8206cad"
                ),
                (
                    5,
                    "aeaba6676f2f246a09ffd077d248e82a6f972f30dde34e975385d2bca45b8322"
                ),
                (
                    6,
                    "859c24958220e9e8ef47e95eaf693913b72077e2220ae9064b7e8a656a810e46"
                ),
                (
                    7,
                    "ca87a649fbec7a96259fe1f92a17f478fd6ffc1d2a60bbef2616cdb01191e6d5"
                ),
            ]
        );
    }

    #[test]
    fn invalid_bundle_is_rejected() {
        let mut bundle = sample_bundle();
        bundle.migrations[0].checksum = "not-the-real-checksum".into();
        assert!(matches!(
            validate_schema_bundle(&bundle),
            Err(MigrationError::InvalidBundle(_))
        ));
    }

    #[test]
    fn checksums_match_python_algorithm() {
        // Pinned value from proofmesh.migrations.checksum_for.
        assert_eq!(
            migration_checksum("runtime-settings", "SELECT 1;"),
            "43859ddba88c9d3a7e3b91f2dd817a299ea1096695e18c97e5bf36ad991fac43"
        );
    }

    #[test]
    fn drift_error_names_version_and_both_checksums() {
        let bundle = sample_bundle();
        let migration = &bundle.migrations[0];
        let recorded = RecordedMigration {
            name: migration.name.clone(),
            checksum: "stored-checksum".into(),
        };
        let error = verify_recorded_checksum(migration, &recorded).unwrap_err();
        let message = error.to_string();
        assert!(message.contains(&migration.version.to_string()));
        assert!(message.contains("stored-checksum"));
        assert!(message.contains(&migration.checksum));
    }

    #[test]
    fn wave4_drop_migrations_retain_score_ledger_and_base_replay() {
        let bundle = sample_bundle();
        let by_version: BTreeMap<i32, &SchemaMigrationDefinition> =
            bundle.migrations.iter().map(|m| (m.version, m)).collect();

        let m36 = by_version
            .get(&36)
            .expect("migration 36 drop-node-summary-changes");
        assert_eq!(m36.name, "drop-node-summary-changes");
        assert!(m36
            .sql
            .contains("DROP TABLE IF EXISTS node_summary_changes"));

        let m37 = by_version
            .get(&37)
            .expect("migration 37 drop-retired-legacy-tables");
        assert_eq!(m37.name, "drop-retired-legacy-tables");
        for tbl in [
            "failure_evidence",
            "proposal_attempts",
            "submission_attempts",
        ] {
            assert!(
                m37.sql.contains(&format!("DROP TABLE IF EXISTS {tbl}")),
                "migration 37 missing drop for {tbl}"
            );
        }
        assert!(
            !m37.sql.contains("DROP TABLE IF EXISTS failure_aggregates"),
            "failure_aggregates is still queried by planner.rs and nodes/overview.rs"
        );

        let m38 = by_version
            .get(&38)
            .expect("migration 38 drop-archived-outbox-and-exploration-tables");
        assert_eq!(m38.name, "drop-archived-outbox-and-exploration-tables");
        assert!(m38.sql.contains("capture_verification_result"));
        for tbl in [
            "node_event_outbox",
            "exploration_events",
            "exploration_grants",
            "exploration_decisions",
            "explorations",
            "exploration_settings",
        ] {
            assert!(
                m38.sql.contains(&format!("DROP TABLE IF EXISTS {tbl}")),
                "migration 38 missing drop for {tbl}"
            );
        }
        // DEC-07 Option A: strictly retain internal_score_events and its triggers.
        for ver in [36, 37, 38] {
            let sql = &by_version[&ver].sql;
            assert!(
                !sql.contains("DROP TABLE IF EXISTS internal_score_events")
                    && !sql.contains("DROP TRIGGER IF EXISTS internal_score_events"),
                "migration {ver} must retain internal_score_events (DEC-07 Option A)"
            );
        }
        // DEC-38 Option A: historical base DDL remains intact for fresh-DB replay.
        for base_table in [
            "CREATE TABLE IF NOT EXISTS node_summary_changes",
            "CREATE TABLE IF NOT EXISTS proposal_attempts",
            "CREATE TABLE IF NOT EXISTS exploration_events",
        ] {
            assert!(
                bundle.base_schema.contains(base_table),
                "base_schema missing historical DDL for fresh-DB replay: {base_table}"
            );
        }
    }
}
