//! Reconcile existing local tasks against a complete catalogue-status response.
use super::{priority::GATEWAY_ORDER, Checkpoint};
use crate::{DataError, PgPoolHandle};
use pm_domain::goldbach_sync::{Detail, ExternalState, Source, Update};
use serde_json::Value;
use sqlx::PgConnection;
use std::collections::BTreeMap;

pub(super) async fn restore(db: &mut PgConnection, id: &str, now: f64) -> Result<(), DataError> {
    let (prior, merged, gateway): (Option<String>, bool, bool) = sqlx::query_as(
        "SELECT (SELECT content FROM task_notes WHERE task_id=t.task_id AND author_role='host'
            AND kind='goldbach_retired_from' AND content<>'GOLDBACH_PROVED' ORDER BY note_id DESC LIMIT 1),
            merged_source IS NOT NULL, EXISTS(SELECT FROM task_notes WHERE task_id=t.task_id
            AND author_role='host' AND kind='goldbach_created') FROM tasks t WHERE task_id=$1")
        .bind(id).fetch_one(&mut *db).await?;
    if prior.is_none() {
        sqlx::query(&format!(
            "UPDATE explorations w SET status='GOLDBACH_PROVED'
            WHERE task_id=$1 AND status='STOPPED' AND {GATEWAY_ORDER}"
        ))
        .bind(id)
        .execute(&mut *db)
        .await?;
    }
    let prior = prior
        .as_deref()
        .unwrap_or(if merged { "MERGED" } else { "ACTIVE" });
    let status = match prior {
        "ACTIVE" if gateway => "GOLDBACH_STANDBY",
        "ACTIVE" | "MERGED" | "PREFLIGHT_PASSED" | "GOLDBACH_STANDBY" => prior,
        _ => return Err(DataError::Conflict("invalid retirement history".into())),
    };
    sqlx::query("UPDATE tasks SET status=$2 WHERE task_id=$1")
        .bind(id)
        .bind(status)
        .execute(&mut *db)
        .await?;
    sqlx::query("INSERT INTO task_notes(task_id,author_member,author_role,authority,kind,content,created_at)
        VALUES($1,'goldbach-gateway:auto','host','authoritative','goldbach_reopened','Goldbach withdrew the proved verdict.',$2)")
        .bind(id).bind(now).execute(db).await?;
    Ok(())
}

/// Load before fetching the catalogue so a competing scheduler invalidates stale reads.
pub struct Scan(Checkpoint);
pub struct Plan {
    checkpoint: Checkpoint,
    required: BTreeMap<String, ExternalState>,
    missing: Vec<String>,
}
fn invalid() -> DataError {
    DataError::Conflict("incomplete or inconsistent catalogue".into())
}
impl Scan {
    pub async fn start(pool: &PgPoolHandle, now: f64) -> Result<Self, DataError> {
        let mut tx = pool.begin_read_only().await?;
        let checkpoint = Checkpoint::load(&mut tx, Source::Host).await?;
        tx.commit().await?;
        if !now.is_finite() || now < checkpoint.progress.retry_after {
            return Err(invalid());
        }
        Ok(Self(checkpoint))
    }
    pub fn checkpoint(&self) -> &Checkpoint {
        &self.0
    }
    pub async fn defer(self, pool: &PgPoolHandle, until: f64) -> Result<Checkpoint, DataError> {
        self.0
            .commit(
                pool.begin_read_write().await?,
                Update::RateLimited { until },
            )
            .await
    }
    pub async fn plan(self, pool: &PgPoolHandle, catalogue: &Value) -> Result<Plan, DataError> {
        let mut entries = BTreeMap::new();
        for row in catalogue["gaps"].as_array().ok_or_else(invalid)? {
            let id = row["id"]
                .as_str()
                .filter(|id| id.len() <= 200 && pm_domain::is_goldbach_gap_id(id))
                .ok_or_else(invalid)?;
            let state = ExternalState::parse(row).ok_or_else(invalid)?;
            if !row["proved"].is_boolean() || entries.insert(id.to_owned(), state).is_some() {
                return Err(invalid());
            }
        }
        let mut tx = pool.begin_read_only().await?;
        let local: Vec<(String,bool,bool)> = sqlx::query_as("SELECT task_id,status='GOLDBACH_PROVED',
            EXISTS(SELECT FROM task_notes WHERE task_id=t.task_id AND author_role='host' AND kind='goldbach_grace_period')
            FROM tasks t WHERE task_id=ANY($1::text[])")
            .bind(entries.keys().collect::<Vec<_>>()).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        let mut required = BTreeMap::new();
        for (id, retired, paused) in local {
            let state = entries.remove(&id).ok_or_else(invalid)?;
            let solved = state == ExternalState::Solved;
            if retired != solved
                || (!solved
                    && (paused
                        || matches!(
                            state,
                            ExternalState::Grace
                                | ExternalState::Review
                                | ExternalState::ClosedClaims
                        )))
            {
                required.insert(id, state);
            }
        }
        Ok(Plan {
            checkpoint: self.0,
            required,
            missing: entries.into_keys().collect(),
        })
    }
}
impl Plan {
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.required.keys().map(String::as_str)
    }
    /// Informational only. No automatic admission, official claims or task creation.
    pub fn missing(&self) -> &[String] {
        &self.missing
    }
    pub async fn defer(self, pool: &PgPoolHandle, until: f64) -> Result<Checkpoint, DataError> {
        self.checkpoint
            .commit(
                pool.begin_read_write().await?,
                Update::RateLimited { until },
            )
            .await
    }
    pub async fn apply(
        mut self,
        pool: &PgPoolHandle,
        mut details: Vec<Detail>,
        now: f64,
    ) -> Result<Checkpoint, DataError> {
        for detail in &mut details {
            let entry = self.required.remove(&detail.task_id).ok_or_else(invalid)?;
            if entry == ExternalState::Solved && detail.state != ExternalState::Solved {
                return Err(invalid());
            }
            if matches!(
                entry,
                ExternalState::Grace | ExternalState::Review | ExternalState::ClosedClaims
            ) && detail.state == ExternalState::Open
            {
                detail.state = ExternalState::Unknown;
            }
        }
        if !self.required.is_empty() {
            return Err(invalid());
        }
        super::priority::apply(
            pool,
            self.checkpoint,
            details,
            now,
            None,
            pm_domain::goldbach_sync::Tier::Full,
        )
        .await
    }
}
