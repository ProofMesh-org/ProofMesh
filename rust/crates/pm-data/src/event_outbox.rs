//! Leased delivery of local state events. Never consumes external submission jobs.
use crate::{DataError, PgPoolHandle};
pub use pm_domain::event_stream::ReplayRange;
use pm_domain::event_stream::{event_id, Reader, Record, EVENT_SCHEMA};
use serde_json::json;
use sqlx::Row;

#[derive(Debug)]
pub struct Delivery {
    pub cursor: i64,
    pub job_seq: i64,
    generation: i64,
    pub record: Option<Record>,
}

impl Delivery {
    fn decode(row: sqlx::postgres::PgRow) -> Result<Self, DataError> {
        let key: String = row.try_get("producer")?;
        let state: String = row.try_get("state")?;
        let business_key: String = row.try_get("job_hash")?;
        let node = business_key.strip_prefix("node:");
        let receipt = business_key.starts_with("gateway:") && state == "ACCEPTED";
        let service = if receipt {
            "goldbach-gateway"
        } else {
            "pm-host"
        };
        let stage = match (node.is_some(), state.as_str()) {
            (false, "ACCEPTED") if receipt => "gateway.receipt",
            (false, "QUEUED") => "job.queued",
            (false, "CLAIMED") => "worker.claim",
            (false, "DONE" | "FAILED" | "EXPIRED") => "job.completed",
            (true, "VERIFIED" | "REJECTED" | "INCONCLUSIVE") => "verification.result",
            _ => "invalid",
        };
        let raw = json!({
            "schema": EVENT_SCHEMA, "event_id": event_id(service, &key),
            "stream": "state", "service":service,
            "stage":stage,"node_id":node,
            "task_id": row.try_get::<String,_>("task_hash")?,
            "job_id": (node.is_none() && !receipt).then_some(&business_key),
            "submission_id":row.try_get::<Option<String>,_>("submission_hash")?,
            "outbox_key":row.try_get::<Option<String>,_>("outbox_hash")?,
            "worker_id": row.try_get::<Option<String>,_>("worker_hash")?,
            "claim_id": row.try_get::<Option<String>,_>("claim_hash")?,
            "source_ms": row.try_get::<i64,_>("source_ms")?, "stored_ms": null,
            "detail": {"state":state,"lease_epoch":(!receipt).then_some(row.try_get::<i32,_>("lease_epoch")?)}
        });
        Ok(Self {
            cursor: row.try_get("cursor_id")?,
            job_seq: row.try_get("job_seq")?,
            generation: row.try_get("generation")?,
            record: Reader::default().read(raw.to_string().as_bytes(), None),
        })
    }

    /// Only the oldest outstanding row per job can run. Expiry fences late writers.
    pub async fn claim(pool: &PgPoolHandle, limit: u16) -> Result<Vec<Self>, DataError> {
        sqlx::query("WITH candidates AS (
          SELECT e.cursor_id FROM node_event_outbox e
          WHERE e.archived_at IS NULL AND e.isolated_reason IS NULL AND e.available_at <= statement_timestamp()
          AND NOT EXISTS (SELECT 1 FROM node_event_outbox p WHERE p.job_hash=e.job_hash
              AND p.job_seq<e.job_seq AND p.archived_at IS NULL)
          ORDER BY e.available_at,e.cursor_id LIMIT $1 FOR UPDATE OF e SKIP LOCKED
        ) UPDATE node_event_outbox o SET generation=generation+1, available_at=clock_timestamp()+interval '60 seconds'
          FROM candidates c WHERE o.cursor_id=c.cursor_id RETURNING o.*,o.producer_key::text AS producer")
          .bind(i64::from(limit.min(64))).fetch_all(pool.pool()).await?.into_iter().map(Self::decode).collect()
    }

    /// Call only after the archive has synced a segment or emergency slot.
    pub async fn acknowledge(self, pool: &PgPoolHandle) -> Result<bool, DataError> {
        self.finish(pool, None).await
    }

    pub async fn retry(self, pool: &PgPoolHandle) -> Result<bool, DataError> {
        let reason = if self.record.is_some() {
            "archive_io"
        } else {
            "invalid_event"
        };
        self.finish(pool, Some(reason)).await
    }

    async fn finish(self, pool: &PgPoolHandle, reason: Option<&str>) -> Result<bool, DataError> {
        let changed = sqlx::query(
            "UPDATE node_event_outbox SET
          archived_at=CASE WHEN $3::text IS NULL THEN clock_timestamp() END,
          failures=failures+CASE WHEN $3 IS NULL THEN 0 ELSE 1 END,
          isolated_reason=CASE WHEN $3='invalid_event' OR failures>=7 THEN $3 END,
          generation=generation+1,
          available_at=clock_timestamp()+interval '1 second' * (1 << least(failures,6))
          WHERE cursor_id=$1 AND generation=$2 AND archived_at IS NULL AND isolated_reason IS NULL
          AND available_at>clock_timestamp()",
        )
        .bind(self.cursor)
        .bind(self.generation)
        .bind(reason)
        .execute(pool.pool())
        .await?;
        Ok(changed.rows_affected() == 1)
    }
}

/// Read-only streaming cursor over a PostgreSQL repeatable-read outbox snapshot.
#[async_trait::async_trait]
pub trait OutboxReplayCursor: Send {
    async fn next_page(&mut self) -> Result<Vec<(i64, Record)>, DataError>;
    async fn close(self: Box<Self>) -> Result<(), DataError>;
}

/// Repository boundary for outbox delivery leasing and repeatable-read replay (`C-055`).
#[async_trait::async_trait]
pub trait EventOutboxRepository: Send + Sync {
    async fn claim_deliveries(&self, limit: u16) -> Result<Vec<Delivery>, DataError>;
    async fn acknowledge_delivery(&self, delivery: Delivery) -> Result<bool, DataError>;
    async fn retry_delivery(&self, delivery: Delivery) -> Result<bool, DataError>;
    async fn open_replay(
        &self,
        range: ReplayRange,
    ) -> Result<Box<dyn OutboxReplayCursor>, DataError>;
}

/// Read-only view without a lease or acknowledgement capability.
pub struct Replay {
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
    range: ReplayRange,
    after: i64,
}
impl Replay {
    pub async fn open(pool: &PgPoolHandle, range: ReplayRange) -> Result<Self, DataError> {
        let (ReplayRange::Cursor(start, end) | ReplayRange::SourceMs(start, end)) = range;
        if start < 0 || end <= start {
            return Err(DataError::InvalidInput("invalid replay range".into()));
        }
        Ok(Self {
            tx: pool.begin_read_only_owned().await?,
            range,
            after: 0,
        })
    }
    pub async fn next_page(&mut self) -> Result<Vec<(i64, Record)>, DataError> {
        let (column, start, end) = match self.range {
            ReplayRange::Cursor(a, b) => ("cursor_id", a, b),
            ReplayRange::SourceMs(a, b) => ("source_ms", a, b),
        };
        let rows = sqlx::query(&format!(
            "SELECT o.*,producer_key::text AS producer FROM node_event_outbox o
            WHERE cursor_id>$1 AND {column}>=$2 AND {column}<$3 ORDER BY cursor_id LIMIT 256"
        ))
        .bind(self.after)
        .bind(start)
        .bind(end)
        .fetch_all(&mut *self.tx)
        .await?;
        let mut page = Vec::with_capacity(rows.len());
        for row in rows {
            let event = Delivery::decode(row)?;
            let record = event
                .record
                .ok_or_else(|| DataError::Decode("invalid outbox record".into()))?;
            page.push((event.cursor, record));
        }
        if let Some((last, _)) = page.last() {
            self.after = *last;
        }
        Ok(page)
    }
    pub async fn close(self) -> Result<(), DataError> {
        self.tx.commit().await?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl OutboxReplayCursor for Replay {
    async fn next_page(&mut self) -> Result<Vec<(i64, Record)>, DataError> {
        Replay::next_page(self).await
    }

    async fn close(self: Box<Self>) -> Result<(), DataError> {
        (*self).close().await
    }
}

#[async_trait::async_trait]
impl EventOutboxRepository for crate::repo::PgRepositories {
    async fn claim_deliveries(&self, limit: u16) -> Result<Vec<Delivery>, DataError> {
        Delivery::claim(&self.pool, limit).await
    }

    async fn acknowledge_delivery(&self, delivery: Delivery) -> Result<bool, DataError> {
        delivery.acknowledge(&self.pool).await
    }

    async fn retry_delivery(&self, delivery: Delivery) -> Result<bool, DataError> {
        delivery.retry(&self.pool).await
    }

    async fn open_replay(
        &self,
        range: ReplayRange,
    ) -> Result<Box<dyn OutboxReplayCursor>, DataError> {
        Ok(Box::new(Replay::open(&self.pool, range).await?))
    }
}
