//! Optimistic-CAS PostgreSQL repository for `runtime_settings` (#336).

use crate::repo::PgRepositories;
use crate::DataError;
use async_trait::async_trait;
use pm_domain::*;
use sqlx::Row;
use std::collections::BTreeMap;

/// Single canonical optimistic-CAS repository for PG 16 `runtime_settings(name, value, version)` (#336).
#[async_trait]
pub trait RuntimeSettingsRepository: Send + Sync {
    async fn read_runtime_setting(
        &self,
        name: &str,
    ) -> Result<Option<RuntimeSettingRecord>, DataError>;

    async fn read_runtime_settings(
        &self,
        names: &[&str],
    ) -> Result<BTreeMap<String, RuntimeSettingRecord>, DataError>;

    /// Optimistic CAS write matching `proofmesh/goldbach_policy.py::save_setting`:
    /// - `expected_version == 0`: inserts with `version = 1` (`ON CONFLICT DO NOTHING`)
    /// - `expected_version > 0`: updates where `name = $2 AND version = $3`, bumping `version`
    /// - returns `DataError::Conflict` if `rows_affected != 1`.
    async fn save_runtime_setting_cas(
        &self,
        name: &str,
        expected_version: i64,
        value_json: &str,
    ) -> Result<RuntimeSettingRecord, DataError>;
}

#[async_trait]
impl RuntimeSettingsRepository for PgRepositories {
    async fn read_runtime_setting(
        &self,
        name: &str,
    ) -> Result<Option<RuntimeSettingRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let row = sqlx::query("SELECT name, value, version FROM runtime_settings WHERE name = $1")
            .bind(name)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        row.map(|r| {
            Ok(RuntimeSettingRecord {
                name: r.try_get("name")?,
                value_json: r.try_get("value")?,
                version: r.try_get("version")?,
            })
        })
        .transpose()
    }

    async fn read_runtime_settings(
        &self,
        names: &[&str],
    ) -> Result<BTreeMap<String, RuntimeSettingRecord>, DataError> {
        if names.is_empty() {
            return Ok(BTreeMap::new());
        }
        let owned: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
        let mut tx = self.pool.begin_read_only().await?;
        let rows =
            sqlx::query("SELECT name, value, version FROM runtime_settings WHERE name = ANY($1)")
                .bind(&owned)
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        let mut out = BTreeMap::new();
        for r in rows {
            let rec = RuntimeSettingRecord {
                name: r.try_get("name")?,
                value_json: r.try_get("value")?,
                version: r.try_get("version")?,
            };
            out.insert(rec.name.clone(), rec);
        }
        Ok(out)
    }

    async fn save_runtime_setting_cas(
        &self,
        name: &str,
        expected_version: i64,
        value_json: &str,
    ) -> Result<RuntimeSettingRecord, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let row = if expected_version > 0 {
            sqlx::query(
                "UPDATE runtime_settings SET value = $1, version = version + 1 \
                 WHERE name = $2 AND version = $3 \
                 RETURNING name, value, version",
            )
            .bind(value_json)
            .bind(name)
            .bind(expected_version)
            .fetch_optional(&mut *tx)
            .await?
        } else {
            sqlx::query(
                "INSERT INTO runtime_settings(name, value, version) VALUES($1, $2, 1) \
                 ON CONFLICT(name) DO NOTHING \
                 RETURNING name, value, version",
            )
            .bind(name)
            .bind(value_json)
            .fetch_optional(&mut *tx)
            .await?
        };
        let Some(row) = row else {
            return Err(DataError::Conflict("配置已更新，请重新载入后再保存".into()));
        };
        let rec = RuntimeSettingRecord {
            name: row.try_get("name")?,
            value_json: row.try_get("value")?,
            version: row.try_get("version")?,
        };
        tx.commit().await?;
        Ok(rec)
    }
}
