//! The dev lineage through 224a4ce2 predates the main-to-dev sync (#1215).
//! Only the version in the leading SQL comment changed between its 33 and 39.

use super::{
    execute_error, expected_ledger, migration_checksum, MigrationError, RecordedMigration,
};
use pm_domain::SchemaMigrationBundle;
use std::collections::BTreeMap;

const PAUSE: &str = "task-pause-reason";
const DEV_33: &str = "adc2db62d15c425a3fcee93580ec4db1e755147e55885a2e1facee37aea95852";
const MAIN_33: &str = "50a0dc4d6039cce271056d28f443d62a4f16952ed30098ba5316779b784e5488";
const ARCHIVE: &str = include_str!("../../../../../proofmesh/schema/sql/compat/dev-0033.sql");

/// Run inside the existing schema lock and transaction, before any checksum
/// adoption. A partial ledger, a mixed lineage or a different SQL body is drift.
pub(super) async fn reconcile(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    bundle: &SchemaMigrationBundle,
    recorded: &mut BTreeMap<i32, RecordedMigration>,
) -> Result<bool, MigrationError> {
    let Some(old) = recorded.get(&33) else {
        return Ok(false);
    };
    if old.name != PAUSE && old.checksum != DEV_33 {
        return Ok(false);
    }
    let Some(ttl) = bundle.migrations.iter().find(|m| m.version == 33) else {
        return Ok(false);
    };
    if ttl.name == PAUSE && ttl.checksum == DEV_33 {
        return Ok(false); // The historical bundle itself.
    }

    let drift = || {
        MigrationError::Drift(
            "cannot reconcile dev migration 33: expected the exact task-pause-reason lineage \
         and its unchanged SQL at 39"
                .into(),
        )
    };
    let pause = bundle
        .migrations
        .iter()
        .find(|m| m.version == 39)
        .ok_or_else(drift)?;
    let prefix = expected_ledger(bundle).take_while(|(v, _, _)| *v < 33);
    let historical_sql = pause
        .sql
        .replacen("-- Migration 0039 ", "-- Migration 0033 ", 1);
    if old.name != PAUSE
        || old.checksum != DEV_33
        || recorded.range(34..).next().is_some()
        || !recorded
            .range(..33)
            .map(|(v, r)| (*v, &r.name, &r.checksum))
            .eq(prefix)
        || ttl.name != "dispatch-guard-ttl"
        || ttl.checksum != MAIN_33
        || !bundle
            .migrations
            .iter()
            .map(|m| m.version)
            .filter(|v| (33..=39).contains(v))
            .eq(33..=39)
        || pause.name != PAUSE
        || !pause.sql.starts_with("-- Migration 0039 ")
        || migration_checksum(PAUSE, &historical_sql) != DEV_33
    {
        return Err(drift());
    }

    let paused: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_attribute
         WHERE attrelid = 'tasks'::regclass AND attname = 'pause_reason'
         AND atttypid = 'text'::regtype AND NOT attnotnull AND NOT attisdropped)",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(execute_error)?;
    if !paused {
        return Err(MigrationError::Drift(
            "dev migration 33 requires tasks.pause_reason of type nullable text".into(),
        ));
    }

    sqlx::raw_sql(ARCHIVE)
        .execute(&mut **tx)
        .await
        .map_err(execute_error)?;
    // Keep the original applied_at. The normal loop must still execute the
    // real dispatch-guard-ttl and all following missing migrations.
    let moved = sqlx::query(
        "UPDATE schema_migrations SET version = 39, checksum = $1
         WHERE version = 33 AND name = $2 AND checksum = $3",
    )
    .bind(&pause.checksum)
    .bind(PAUSE)
    .bind(DEV_33)
    .execute(&mut **tx)
    .await
    .map_err(execute_error)?;
    if moved.rows_affected() != 1 {
        return Err(drift());
    }
    recorded.remove(&33);
    recorded.insert(
        39,
        RecordedMigration {
            name: pause.name.clone(),
            checksum: pause.checksum.clone(),
        },
    );
    Ok(true)
}
