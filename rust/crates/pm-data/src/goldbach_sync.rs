//! Persist the scheduler checkpoint on the caller's business transaction.
pub mod autofill;
pub mod catalogue;
pub mod catalogue_cache;
pub mod import;
pub mod priority;
pub mod scan;
use crate::DataError;
use pm_domain::goldbach_sync::{Progress, Source, Update};
use sqlx::{Postgres, Transaction};

#[derive(Debug)]
pub struct Checkpoint {
    source: Source,
    progress: Progress,
    version: i64,
}
impl Checkpoint {
    pub fn progress(&self) -> &Progress {
        &self.progress
    }
    pub fn version(&self) -> i64 {
        self.version
    }

    pub async fn load(
        tx: &mut Transaction<'_, Postgres>,
        source: Source,
    ) -> Result<Self, DataError> {
        let row: Option<(String, i64)> =
            sqlx::query_as("SELECT value,version FROM runtime_settings WHERE name=$1")
                .bind(source.key())
                .fetch_optional(&mut **tx)
                .await?;
        let (raw, version) = row.unwrap_or_else(|| ("{}".into(), 0));
        let value = serde_json::from_str(&raw)
            .map_err(|_| DataError::Decode("invalid sync checkpoint".into()))?;
        let progress = Progress::read(&value)
            .ok_or_else(|| DataError::Decode("unknown sync checkpoint version".into()))?;
        Ok(Self {
            source,
            progress,
            version,
        })
    }
    /// Consume the transaction so a conflict cannot leave business changes
    /// committed without the matching cursor. No network I/O while locked.
    pub async fn commit(
        self,
        tx: Transaction<'_, Postgres>,
        update: Update,
    ) -> Result<Self, DataError> {
        let progress = self
            .progress
            .advance(update)
            .ok_or_else(|| DataError::Conflict("invalid or stale sync transition".into()))?;
        self.commit_progress(tx, progress).await
    }

    async fn commit_progress(
        self,
        mut tx: Transaction<'_, Postgres>,
        progress: Progress,
    ) -> Result<Self, DataError> {
        let payload = serde_json::to_string(&progress)
            .map_err(|_| DataError::Decode("invalid sync progress".into()))?;
        let changed = if self.version == 0 {
            sqlx::query("INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1) ON CONFLICT(name) DO NOTHING")
                .bind(self.source.key()).bind(payload).execute(&mut *tx).await?
        } else {
            sqlx::query("UPDATE runtime_settings SET value=$2, version=version+1 WHERE name=$1 AND version=$3")
                .bind(self.source.key()).bind(payload).bind(self.version).execute(&mut *tx).await?
        };
        if changed.rows_affected() != 1 {
            return Err(DataError::Conflict("sync checkpoint changed".into()));
        }
        tx.commit().await?;
        Ok(Self {
            source: self.source,
            progress,
            version: self.version + 1,
        })
    }
}

/// IDs and selection reasons only. Keep source data outside scheduling logs.
#[derive(Debug, PartialEq)]
pub struct PriorityTask {
    pub task_id: String,
    pub leased_nodes: i64,
    pub leased_explorations: i64,
    pub focused: bool,
    pub grace_paused: bool,
    pub research_enabled: bool,
    pub priority: i32,
}

pub async fn priority_tasks(
    tx: &mut Transaction<'_, Postgres>,
    now: f64,
    limit: u16,
) -> Result<Vec<PriorityTask>, DataError> {
    use sqlx::Row;
    if !now.is_finite() || now < 0. {
        return Err(DataError::Query("invalid sync time".into()));
    }
    let sql = format!(
        "{ELIGIBLE}
    ORDER BY (leased_nodes+leased_explorations) DESC,focused DESC,priority DESC,task_id LIMIT $2"
    );
    let rows = sqlx::query(&sql)
        .bind(now)
        .bind(i64::from(limit.clamp(1, 256)))
        .fetch_all(&mut **tx)
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok(PriorityTask {
                task_id: row.try_get("task_id")?,
                leased_nodes: row.try_get("leased_nodes")?,
                leased_explorations: row.try_get("leased_explorations")?,
                focused: row.try_get("focused")?,
                grace_paused: row.try_get("grace_paused")?,
                research_enabled: row.try_get("research_enabled")?,
                priority: row.try_get("priority")?,
            })
        })
        .collect()
}

const ELIGIBLE: &str = "SELECT * FROM (
        SELECT t.task_id,t.status,t.priority,COALESCE(s.enabled,0)<>0 AS research_enabled,
          (SELECT count(*) FROM nodes n WHERE n.task_id=t.task_id AND n.status='LEASED'
            AND (n.lease_expires_at IS NULL OR n.lease_expires_at>$1)) AS leased_nodes,
          (SELECT count(*) FROM explorations w WHERE w.task_id=t.task_id AND w.status='LEASED'
            AND (w.expires_at IS NULL OR w.expires_at>$1)) AS leased_explorations,
          EXISTS(SELECT FROM task_notes f WHERE f.task_id=t.task_id AND f.author_role='host'
            AND f.kind='goldbach_focus_selected') AS focused,
          EXISTS(SELECT FROM task_notes g WHERE g.task_id=t.task_id AND g.author_role='host'
            AND g.kind='goldbach_grace_period') AS grace_paused
        FROM tasks t LEFT JOIN exploration_settings s ON s.task_id=t.task_id
        WHERE t.task_id LIKE 'L-%' AND t.status IN ('ACTIVE','GOLDBACH_STANDBY','MERGED','PREFLIGHT_PASSED')
    ) q WHERE leased_nodes>0 OR leased_explorations>0 OR focused OR grace_paused
        OR (priority>=50 AND status IN ('ACTIVE','GOLDBACH_STANDBY'))";
