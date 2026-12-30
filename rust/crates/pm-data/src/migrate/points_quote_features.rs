use super::{execute_error, MigrationError};
use pm_domain::SchemaMigrationBundle;
use sqlx::PgConnection;

pub(super) const VERSION: i32 = 26123006;
const NAME: &str = "points-quote-features";

fn definition(bundle: &SchemaMigrationBundle) -> Option<&pm_domain::SchemaMigrationDefinition> {
    bundle
        .migrations
        .iter()
        .find(|migration| migration.version == VERSION && migration.name == NAME)
}

async fn column_ready(conn: &mut PgConnection) -> Result<bool, MigrationError> {
    sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT FROM information_schema.columns
             WHERE table_schema = current_schema()
               AND table_name = 'nodes'
               AND column_name = 'points_created_at'
         )",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(execute_error)
}

async fn index_state(conn: &mut PgConnection) -> Result<Option<bool>, MigrationError> {
    sqlx::query_scalar(
        "SELECT CASE WHEN c.oid IS NULL THEN NULL
                     ELSE i.indisvalid AND i.indisready AND i.indislive END
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
           LEFT JOIN pg_index i ON i.indexrelid = c.oid
          WHERE n.nspname = current_schema()
            AND c.relname = 'points_quote_finished_proof_jobs'",
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(execute_error)
}

const ONLINE_QUOTE_INDEX: &str = "\
CREATE INDEX CONCURRENTLY points_quote_finished_proof_jobs\n\
    ON external_verification_jobs(node_id, node_version, created_at)\n\
    WHERE operation = 'submit_proof' AND NOT pending;";

pub(super) async fn verify(conn: &mut PgConnection) -> Result<(), MigrationError> {
    if !column_ready(conn).await? {
        return Err(MigrationError::Drift(
            "26123006: nodes.points_created_at is missing".into(),
        ));
    }
    if index_state(conn).await? != Some(true) {
        return Err(MigrationError::Drift(
            "26123006: points_quote_finished_proof_jobs is missing or invalid".into(),
        ));
    }
    Ok(())
}

pub(super) async fn prepare(
    conn: &mut PgConnection,
    bundle: &SchemaMigrationBundle,
) -> Result<bool, MigrationError> {
    let Some(migration) = definition(bundle) else {
        return Ok(false);
    };
    let has_ledger: bool =
        sqlx::query_scalar("SELECT to_regclass('schema_migrations') IS NOT NULL")
            .fetch_one(&mut *conn)
            .await
            .map_err(execute_error)?;
    if !has_ledger {
        return Ok(false);
    }
    let has_required_relations: bool = sqlx::query_scalar(
        "SELECT to_regclass('nodes') IS NOT NULL
             AND to_regclass('external_verification_jobs') IS NOT NULL",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(execute_error)?;
    if !has_required_relations {
        return Ok(false);
    }
    let already_recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT FROM schema_migrations WHERE version = $1
         )",
    )
    .bind(VERSION)
    .fetch_optional(&mut *conn)
    .await
    .map_err(execute_error)?
    .unwrap_or(false);
    if already_recorded {
        verify(conn).await?;
        return Ok(false);
    }
    if !column_ready(conn).await? {
        sqlx::query(
            "ALTER TABLE nodes ADD COLUMN IF NOT EXISTS points_created_at DOUBLE PRECISION",
        )
        .execute(&mut *conn)
        .await
        .map_err(execute_error)?;
    }
    sqlx::query(
        "ALTER TABLE nodes ALTER COLUMN points_created_at
         SET DEFAULT EXTRACT(EPOCH FROM clock_timestamp())",
    )
    .execute(&mut *conn)
    .await
    .map_err(execute_error)?;
    if index_state(conn).await? != Some(true) {
        if index_state(conn).await?.is_some() {
            return Err(MigrationError::Drift(
                "26123006: invalid points_quote_finished_proof_jobs already exists".into(),
            ));
        }
        let _ = migration;
        sqlx::raw_sql(ONLINE_QUOTE_INDEX)
            .execute(&mut *conn)
            .await
            .map_err(execute_error)?;
    }
    verify(conn).await?;
    Ok(true)
}
