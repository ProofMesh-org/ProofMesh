//! Online preparation of 0043 on an existing 0042 schema. Only the index
//! can outlive a failed migration. Its ledger row is always transactional.

use super::{execute_error, expected_ledger, MigrationError};
use pm_domain::{SchemaMigrationBundle, SchemaMigrationDefinition};
use sqlx::PgConnection;

pub(super) const VERSION: i32 = 43;
const NAME: &str = "leased-owner-index";
// Pin the one statement allowed to run outside the transaction. Keep the
// original 0043 SQL and checksum for fresh installs and existing ledgers.
const CHECKSUM: &str = "7ee883c89716d6db5f2c72086c73fd62538658bd2f9c8c5da0417577efb1e74e";

pub(super) fn definition(bundle: &SchemaMigrationBundle) -> Option<&SchemaMigrationDefinition> {
    bundle
        .migrations
        .iter()
        .find(|m| m.version == VERSION && m.name == NAME)
}

pub(super) fn validate(bundle: &SchemaMigrationBundle) -> Result<(), MigrationError> {
    if definition(bundle).is_some_and(|m| m.checksum != CHECKSUM) {
        return Err(MigrationError::InvalidBundle(
            "0043: unexpected leased-owner-index SQL; refusing to change the build mode".into(),
        ));
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
enum State {
    Missing,
    Invalid(i64),
    Ready,
}

async fn state(conn: &mut PgConnection) -> Result<State, MigrationError> {
    // Compare the complete PG16 definition, including the relation, access
    // method, ordering, key, predicate and absence of INCLUDE/UNIQUE. A name
    // collision must never authorize a DROP, even on an invalid index.
    let row: Option<(i64, bool, bool)> = sqlx::query_as(
        r#"SELECT c.oid::bigint, COALESCE(i.indrelid = to_regclass('nodes')
                     AND pg_get_indexdef(i.indexrelid) = format(
                         'CREATE INDEX nodes_leased_by_owner ON %I.nodes USING btree ("left"(split_part(claimed_by, '':''::text, 1), 64)) WHERE (status = ''LEASED''::text)',
                         current_schema()), false),
                  COALESCE(i.indisvalid AND i.indisready AND i.indislive, false)
             FROM pg_catalog.pg_class c
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             LEFT JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid
            WHERE n.nspname = current_schema() AND c.relname = 'nodes_leased_by_owner'"#,
    )
    .fetch_optional(conn)
    .await
    .map_err(execute_error)?;
    match row {
        None => Ok(State::Missing),
        Some((_, true, true)) => Ok(State::Ready),
        Some((oid, true, false)) => Ok(State::Invalid(oid)),
        Some((_, false, _)) => Err(MigrationError::Drift(
            "0043: unexpected definition of nodes_leased_by_owner; inspect the existing object"
                .into(),
        )),
    }
}

async fn build_state(conn: &mut PgConnection) -> Result<State, MigrationError> {
    let initial = state(conn).await?;
    let State::Invalid(oid) = initial else {
        return Ok(initial);
    };
    // An independent DBA build may expose an INVALID entry while
    // it is still working. Never queue a DROP behind such a build.
    let busy: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM pg_catalog.pg_locks
         WHERE database=(SELECT oid FROM pg_catalog.pg_database WHERE datname=current_database())
           AND relation='nodes'::regclass AND mode='ShareUpdateExclusiveLock'
           AND granted AND pid IS DISTINCT FROM pg_backend_pid())",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(execute_error)?;
    if busy {
        return Err(MigrationError::Execute(
            "0043: nodes is undergoing maintenance; retry after it finishes".into(),
        ));
    }

    // The builder could have completed and released its lock between the
    // catalog and lock probes. Use a new snapshot, reusing a finished index.
    // An invalid replacement is not the object we inspected. Never drop it.
    after_lock_probe(oid, state(conn).await?)
}

fn after_lock_probe(oid: i64, refreshed: State) -> Result<State, MigrationError> {
    match refreshed {
        State::Invalid(current) if current != oid => Err(MigrationError::Drift(
            "0043: nodes_leased_by_owner changed during inspection; recheck maintenance".into(),
        )),
        current => Ok(current),
    }
}

pub(super) async fn verify(conn: &mut PgConnection) -> Result<(), MigrationError> {
    if state(conn).await? != State::Ready {
        return Err(MigrationError::Drift(
            "0043: nodes_leased_by_owner is missing or invalid".into(),
        ));
    }
    Ok(())
}

/// Require the exact 0042 prefix before doing any standalone DDL. An
/// explicit prepare never bootstraps a tenant or upgrades previous versions.
/// An ordinary migrate retains the original atomic path on older schemas,
/// where 0041/0042 themselves require an offline window.
pub(super) async fn prepare(
    conn: &mut PgConnection,
    bundle: &SchemaMigrationBundle,
    explicit: bool,
) -> Result<bool, MigrationError> {
    let Some(migration) = definition(bundle) else {
        if explicit {
            return Err(MigrationError::InvalidBundle(
                "missing canonical 0043".into(),
            ));
        }
        return Ok(false);
    };
    let has_ledger: bool =
        sqlx::query_scalar("SELECT to_regclass('schema_migrations') IS NOT NULL")
            .fetch_one(&mut *conn)
            .await
            .map_err(execute_error)?;
    let (previous, applied) = if has_ledger {
        sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM schema_migrations WHERE version=42),
                    EXISTS (SELECT 1 FROM schema_migrations WHERE version=43)",
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(execute_error)?
    } else {
        (false, false)
    };
    if !explicit && (!previous || applied) {
        return Ok(false);
    }
    let drift = || {
        MigrationError::Drift(
            "0043: expected the verified 0042 ledger before online preparation".into(),
        )
    };
    if !previous {
        return Err(drift());
    }
    // Older ledgers can predate the checksum column. Only --migrate can
    // adopt missing checksums, inside its usual transaction after the build.
    let actual: Vec<(i32, String, Option<String>)> = sqlx::query_as(
        "SELECT version, name, to_jsonb(m)->>'checksum' FROM schema_migrations m ORDER BY version",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(execute_error)?;
    let through = if applied { VERSION } else { VERSION - 1 };
    let mut expected = expected_ledger(bundle).take_while(|(v, _, _)| *v <= through);
    for (v, name, sum) in &actual {
        let Some((ev, en, es)) = expected.next() else {
            return Err(drift());
        };
        let legacy = !explicit && sum.as_deref().unwrap_or_default().is_empty();
        if *v != ev || name != en || (!legacy && sum.as_ref() != Some(es)) {
            return Err(MigrationError::Drift(format!(
                "0043: expected version {ev} ({en}, {es}) before online preparation, found {v} ({name}, {sum:?})"
            )));
        }
    }
    if expected.next().is_some() {
        return Err(drift());
    }
    if applied {
        verify(conn).await?;
        return Ok(false);
    }

    match build_state(conn).await? {
        State::Ready => return Ok(true),
        State::Invalid(_) => {
            sqlx::query("DROP INDEX CONCURRENTLY nodes_leased_by_owner")
                .execute(&mut *conn)
                .await
                .map_err(execute_error)?;
        }
        State::Missing => {}
    }
    let online = migration.sql.replacen(
        "CREATE INDEX IF NOT EXISTS nodes_leased_by_owner",
        "CREATE INDEX CONCURRENTLY nodes_leased_by_owner",
        1,
    );
    sqlx::raw_sql(&online)
        .execute(&mut *conn)
        .await
        .map_err(execute_error)?;
    verify(conn).await?;
    Ok(true)
}

#[test]
fn retry_respects_changes_during_the_lock_probe() {
    assert_eq!(after_lock_probe(101, State::Ready), Ok(State::Ready));
    assert_eq!(after_lock_probe(101, State::Missing), Ok(State::Missing));
    assert_eq!(
        after_lock_probe(101, State::Invalid(101)),
        Ok(State::Invalid(101))
    );
    assert!(matches!(
        after_lock_probe(101, State::Invalid(102)),
        Err(MigrationError::Drift(_))
    ));
}
