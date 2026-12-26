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

// Historical dev release 66a610c9 (deployment 50432318174) included these
// three migrations before the research branch was split out. Migration 0016
// reserves this gap. They form one additional, fully pinned ledger prefix.
const RESEARCH: [(i32, &str, &str); 3] = [
    (
        13,
        "research-closeout-ledger",
        "59e807349c7f54021efeaeb1560cfce033f92b573f2e7baca9dfb6ea264df203",
    ),
    (
        14,
        "research-closeout-hardening",
        "524c4b74f199795aaab3e32b204a7ea073b7bae737803aadbc7a9451373693bc",
    ),
    (
        15,
        "research-closeout-extended",
        "75998770400392298242a2d04b99fb29ed9334fde6e45612cdc378dd10c3d410",
    ),
];

fn check_prefix(
    bundle: &SchemaMigrationBundle,
    recorded: &BTreeMap<i32, RecordedMigration>,
) -> Result<bool, MigrationError> {
    if let Some((v, _)) = recorded.range(34..).next() {
        return Err(MigrationError::Drift(format!(
            "cannot reconcile dev 33 with later migration {v}"
        )));
    }
    let research = recorded.range(13..=15).next().is_some();
    if research {
        for (v, name, checksum) in RESEARCH {
            if !recorded
                .get(&v)
                .is_some_and(|r| r.name == name && r.checksum == checksum)
            {
                return Err(MigrationError::Drift(format!(
                    "dev 33: missing or mismatched archived research migration {v}"
                )));
            }
        }
    }
    // Compare every other row, including baseline, without adopting unknown
    // checksums. No arbitrary out-of-manifest version is permissible.
    let mut rows = recorded
        .range(..33)
        .filter(|(v, _)| !(13..=15).contains(*v));
    for (v, name, checksum) in expected_ledger(bundle).take_while(|(v, _, _)| *v < 33) {
        let Some((&found, row)) = rows.next() else {
            return Err(MigrationError::Drift(format!(
                "dev 33: missing migration {v}"
            )));
        };
        if found != v {
            return Err(MigrationError::Drift(format!(
                "dev 33: expected migration {v}, found version {found}"
            )));
        }
        if &row.name != name || &row.checksum != checksum {
            return Err(MigrationError::Drift(format!(
                "dev 33: migration {v} has a different name or checksum"
            )));
        }
    }
    if let Some((v, _)) = rows.next() {
        return Err(MigrationError::Drift(format!(
            "dev 33: unexpected migration {v}"
        )));
    }
    Ok(research)
}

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
    let research = check_prefix(bundle, recorded)?;
    let historical_sql = pause
        .sql
        .replacen("-- Migration 0039 ", "-- Migration 0033 ", 1);
    if old.name != PAUSE
        || old.checksum != DEV_33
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
    if research {
        // Only move a row out of the live ledger if the just-created archive
        // holds its exact original identity and timestamp. No research table
        // or application record is modified.
        let retired = sqlx::query(
            "DELETE FROM schema_migrations AS live
             USING pm_dev33_schema_migrations AS saved
             WHERE live.version BETWEEN 13 AND 15 AND live.version = saved.version
               AND live.name = saved.name AND live.checksum = saved.checksum
               AND live.applied_at = saved.applied_at",
        )
        .execute(&mut **tx)
        .await
        .map_err(execute_error)?;
        if retired.rows_affected() != RESEARCH.len() as u64 {
            return Err(MigrationError::Drift(
                "dev 33: archived research ledger changed during migration".into(),
            ));
        }
        for (v, _, _) in RESEARCH {
            recorded.remove(&v);
        }
    }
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
