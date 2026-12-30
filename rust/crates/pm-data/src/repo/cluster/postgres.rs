use super::dispatch::{CACHE_FAMILIES, CLAIM_NODES, DISPATCH_NODES, DISPATCH_TASKS};
use super::live::{member_presence, snapshot};
use super::notices::{BROADCAST_OVERVIEW_LEASES, BROADCAST_OVERVIEW_NOTICES};
use super::*;
use sqlx::Row;

#[async_trait]
impl ClusterRepository for PgRepositories {
    async fn health_check(&self) -> Result<(), DataError> {
        self.pool.health_check().await
    }
    async fn maintenance(&self) -> Result<MaintenanceState, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = maintenance(&mut tx).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn schedule_policy(&self, now: f64) -> Result<SchedulePolicyRecord, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = policy(&mut tx, now).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn notice_feed(
        &self,
        now: f64,
        query: &NoticeFeedQuery,
    ) -> Result<Vec<SiteNoticeRecord>, DataError> {
        let mut tx = if query.record_delivery
            && query.audience == "agent"
            && query.member.as_deref().is_some_and(|id| !id.is_empty())
        {
            self.pool.begin_read_write().await?
        } else {
            self.pool.begin_read_only().await?
        };
        let (value, _) = notice_page(&mut tx, now, query).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn cluster_live_snapshot(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = snapshot(&mut tx, now, online_window_seconds, None, false).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn leaderboard_revision(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<Option<(String, ClusterLiveRaw)>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        // As in the session rollup, compare the complete MVCC snapshot (including
        // in-progress writers), never MAX(id) or updated_at. Any commit can cause
        // a conservative miss, including in-place corrections and deletions.
        let revision = sqlx::query_scalar(
            "SELECT json_build_array(current_database(), pg_postmaster_start_time(),
                pg_is_in_recovery(), current_user, current_schema(),
                'nodes'::regclass::oid, pg_relation_filenode('nodes'),
                'contribution_sessions'::regclass::oid, pg_relation_filenode('contribution_sessions'),
                'tasks'::regclass::oid, pg_relation_filenode('tasks'),
                pg_current_snapshot()::text)::text",
        ).fetch_one(&mut *tx).await?;
        let presence = member_presence(&mut tx, now, online_window_seconds).await?;
        tx.commit().await?;
        Ok(Some((revision, presence)))
    }

    async fn leaderboard_projection(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.leaderboard_projection_inner(now, online_window_seconds, true)
            .await
    }
    async fn leaderboard_projection_compact(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.leaderboard_projection_inner(now, online_window_seconds, false)
            .await
    }
    async fn online_projection(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let raw = member_presence(&mut tx, now, online_window_seconds).await?;
        tx.commit().await?;
        Ok(raw)
    }
    async fn live_projection_with_details(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
        task_details: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.live_projection_inner(now, online_window_seconds, private, task_details, true)
            .await
    }
    async fn live_projection_compact(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
        task_details: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.live_projection_inner(now, online_window_seconds, private, task_details, false)
            .await
    }

    async fn dispatch_tasks(&self, backend: &str) -> Result<Vec<DispatchTaskRow>, DataError> {
        self.dispatch_tasks_for(backend, None).await
    }

    async fn dispatch_tasks_for(
        &self,
        backend: &str,
        task_ids: Option<&[String]>,
    ) -> Result<Vec<DispatchTaskRow>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows = list::<DispatchTaskRow>(
            &mut tx,
            sqlx::query(DISPATCH_TASKS).bind(backend).bind(task_ids),
        )
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    async fn dispatch_read_batch(
        &self,
        task_ids: &[String],
        now: f64,
        include_preview: bool,
        include_holes: bool,
    ) -> Result<DispatchReadBatch, DataError> {
        if task_ids.is_empty() {
            return Ok(DispatchReadBatch::default());
        }
        let mut tx = self.pool.begin_read_only().await?;
        let mut batch = DispatchReadBatch::default();
        let nodes = if include_preview {
            DISPATCH_NODES
        } else {
            CLAIM_NODES
        };
        for row in sqlx::query(nodes)
            .bind(now)
            .bind(task_ids)
            .fetch_all(&mut *tx)
            .await?
        {
            let task_id: String = row.try_get("task_id")?;
            batch
                .nodes
                .entry(task_id)
                .or_default()
                .push(rows::dispatch_node(&row, include_preview)?);
        }
        for row in sqlx::query(CACHE_FAMILIES)
            .bind(task_ids)
            .fetch_all(&mut *tx)
            .await?
        {
            let task_id: String = row.try_get("task_id")?;
            let item = (row.try_get("node_id")?, row.try_get("model_family")?);
            batch.cache_families.entry(task_id).or_default().push(item);
        }
        if include_preview {
            for row in sqlx::query(tasks::FAILURE_HISTORY)
                .bind(task_ids)
                .bind(now)
                .fetch_all(&mut *tx)
                .await?
            {
                let task_id: String = row.try_get("task_id")?;
                batch
                    .failures
                    .entry(task_id)
                    .or_default()
                    .push(TaskFailureClassRecord::decode(&row)?);
            }
        }
        if include_holes {
            for row in sqlx::query(SKELETON_HOLES)
                .bind(task_ids)
                .fetch_all(&mut *tx)
                .await?
            {
                let task_id: String = row.try_get("task_id")?;
                batch
                    .holes
                    .entry(task_id)
                    .or_default()
                    .push(SkeletonHoleReceipt::decode(&row)?);
            }
        }
        tx.commit().await?;
        Ok(batch)
    }

    async fn broadcasts_overview(&self, now: f64) -> Result<BroadcastOverviewRaw, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let schedule = policy(&mut tx, now).await?;
        let notice_rows = sqlx::query(BROADCAST_OVERVIEW_NOTICES)
            .fetch_all(&mut *tx)
            .await?;
        let mut notices = Vec::with_capacity(notice_rows.len());
        for row in notice_rows {
            notices.push(BroadcastNoticeOverview {
                id: row.try_get("id")?,
                publisher: row.try_get("publisher")?,
                request_key: row.try_get("request_key")?,
                audience: row.try_get("audience")?,
                body: row.try_get("body")?,
                level: row.try_get("level")?,
                public: row.try_get::<i32, _>("public")? != 0,
                action: row.try_get("action")?,
                task_id: row.try_get("task_id")?,
                created_at: row.try_get("created_at")?,
                starts_at: row.try_get("starts_at")?,
                expires_at: row.try_get("expires_at")?,
                deadline: row.try_get("deadline")?,
                revoked_at: row.try_get("revoked_at")?,
                revoked_by: row.try_get("revoked_by")?,
                delivered: row.try_get("delivered")?,
                acknowledged: row.try_get("acknowledged")?,
            });
        }
        let lease_rows = sqlx::query(BROADCAST_OVERVIEW_LEASES)
            .bind(now)
            .fetch_all(&mut *tx)
            .await?;
        let mut leases = Vec::with_capacity(lease_rows.len());
        for row in lease_rows {
            leases.push(BroadcastLeaseRecord {
                queue: row.try_get("queue")?,
                holder: row.try_get("holder")?,
                expires_at: row.try_get("expires_at")?,
            });
        }
        tx.commit().await?;
        Ok(BroadcastOverviewRaw {
            schedule,
            notices,
            leases,
        })
    }
}
