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
    let has_previous: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT FROM schema_migrations WHERE version = 26123005
         )",
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(execute_error)?
    .unwrap_or(false);
    if !has_previous {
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
            "ALTER TABLE nodes
             ADD COLUMN points_created_at DOUBLE PRECISION
             DEFAULT EXTRACT(EPOCH FROM clock_timestamp())",
        )
        .execute(&mut *conn)
        .await
        .map_err(execute_error)?;
    }
    if index_state(conn).await? != Some(true) {
        if index_state(conn).await?.is_some() {
            return Err(MigrationError::Drift(
                "26123006: invalid points_quote_finished_proof_jobs already exists".into(),
            ));
        }
        let sql = migration
            .sql
            .replace(
                "CREATE INDEX points_quote_finished_proof_jobs",
                "CREATE INDEX CONCURRENTLY points_quote_finished_proof_jobs",
            )
            .replace(
                "ALTER TABLE nodes ADD COLUMN points_created_at DOUBLE PRECISION;",
                "",
            );
        let index_sql = sql
            .lines()
            .find(|line| line.trim_start().starts_with("CREATE INDEX CONCURRENTLY"))
            .ok_or_else(|| {
                MigrationError::InvalidBundle(
                    "26123006: canonical concurrent index statement is missing".into(),
                )
            })?;
        sqlx::raw_sql(index_sql)
            .execute(&mut *conn)
            .await
            .map_err(execute_error)?;
    }
    verify(conn).await?;
    Ok(true)
}
