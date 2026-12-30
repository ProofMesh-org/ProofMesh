use super::*;

async fn isolate_tx_search_path(tx: &mut PgConnection) -> Result<(), DataError> {
    let active_schema: Option<String> = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(&mut *tx)
        .await?;
    let Some(active_schema) = active_schema else {
        return Err(DataError::Query(
            "PostgreSQL session has no active current_schema()".into(),
        ));
    };
    sqlx::query("SELECT pg_catalog.set_config('search_path', pg_catalog.quote_ident($1), true)")
        .bind(&active_schema)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

#[async_trait]
impl SchemaMigrationRepository for PgRepositories {
    async fn list_recorded_migrations(&self) -> Result<Vec<RecordedMigrationRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        isolate_tx_search_path(&mut tx).await?;
        let rows = sqlx::query(
            "SELECT version, name, applied_at, COALESCE(checksum, '') AS checksum \
             FROM schema_migrations ORDER BY version",
        )
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows.iter()
            .map(|r| {
                Ok(RecordedMigrationRecord {
                    version: r.try_get("version")?,
                    name: r.try_get("name")?,
                    applied_at: r.try_get("applied_at")?,
                    checksum: r.try_get("checksum")?,
                })
            })
            .collect()
    }

    async fn adopt_migration_checksum(
        &self,
        version: i32,
        checksum: &str,
    ) -> Result<bool, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        isolate_tx_search_path(&mut tx).await?;
        let res = sqlx::query(
            "UPDATE schema_migrations SET checksum = $1 WHERE version = $2 AND checksum = ''",
        )
        .bind(checksum)
        .bind(version)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected() > 0)
    }
}
