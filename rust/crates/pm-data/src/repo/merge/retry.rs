use super::{lock_task_merge_retry, DataError, PgRepositories};
use sqlx::Row;

impl PgRepositories {
    /// Check or initialize persistent retry state for `(task_id, generation)` under
    /// the standardized 2-arg schema+task advisory lock. Returns `Ok(None)` when
    /// backoff has not yet elapsed (`now < retry_at`), or `Ok(Some(attempt))` when
    /// ready to poll/enqueue.
    pub async fn prepare_merge_retry(
        &self,
        task_id: &str,
        generation: &str,
        now: f64,
    ) -> Result<Option<u64>, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        lock_task_merge_retry(&mut tx, task_id).await?;
        let existing = sqlx::query(
            "SELECT generation, attempt, retry_at \
             FROM task_merge_retries WHERE task_id = $1 FOR UPDATE",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = existing {
            let stored_gen: String = row.try_get("generation")?;
            let attempt_i64: i64 = row.try_get("attempt")?;
            let retry_at: f64 = row.try_get("retry_at")?;
            // A load deferral preserves the verifier generation and attempt.
            // Restore the original key so schedule_merge_retry can match it.
            let verifier_gen = stored_gen
                .split_once(":load:")
                .map_or(stored_gen.as_str(), |(id, _)| id);
            if verifier_gen == generation {
                let attempt = u64::try_from(attempt_i64).map_err(|_| {
                    DataError::Decode(format!("invalid merge retry attempt: {attempt_i64}"))
                })?;
                if now < retry_at {
                    tx.commit().await?;
                    return Ok(None);
                }
                if stored_gen != generation {
                    sqlx::query("UPDATE task_merge_retries SET generation=$2 WHERE task_id=$1")
                        .bind(task_id)
                        .bind(generation)
                        .execute(&mut *tx)
                        .await?;
                }
                tx.commit().await?;
                return Ok(Some(attempt));
            }
        }
        sqlx::query(
            "INSERT INTO task_merge_retries(task_id, generation, attempt, retry_at, updated_at) \
             VALUES($1, $2, 1, $3, $3) \
             ON CONFLICT (task_id) DO UPDATE \
                 SET generation = EXCLUDED.generation, \
                     attempt = 1, \
                     retry_at = EXCLUDED.retry_at, \
                     updated_at = EXCLUDED.updated_at",
        )
        .bind(task_id)
        .bind(generation)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(1))
    }

    /// Persist the next retry deadline (and optionally incremented attempt counter)
    /// for `(task_id, generation, attempt)` under the per-task advisory lock.
    pub async fn schedule_merge_retry(
        &self,
        task_id: &str,
        generation: &str,
        attempt: u64,
        next_attempt: u64,
        retry_at: f64,
        now: f64,
    ) -> Result<(), DataError> {
        let attempt_i64 = i64::try_from(attempt)
            .map_err(|_| DataError::InvalidInput("merge retry attempt out of range".into()))?;
        let next_i64 = i64::try_from(next_attempt.min(i64::MAX as u64))
            .map_err(|_| DataError::InvalidInput("next merge retry attempt out of range".into()))?;
        let mut tx = self.pool.begin_read_write().await?;
        lock_task_merge_retry(&mut tx, task_id).await?;
        sqlx::query(
            "UPDATE task_merge_retries \
             SET attempt = $4, retry_at = $5, updated_at = $6 \
             WHERE task_id = $1 AND generation = $2 AND attempt = $3",
        )
        .bind(task_id)
        .bind(generation)
        .bind(attempt_i64)
        .bind(next_i64)
        .bind(retry_at)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Remove persisted retry state for `task_id` under the per-task advisory lock.
    pub async fn clear_merge_retry(&self, task_id: &str) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        lock_task_merge_retry(&mut tx, task_id).await?;
        sqlx::query("DELETE FROM task_merge_retries WHERE task_id = $1")
            .bind(task_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
