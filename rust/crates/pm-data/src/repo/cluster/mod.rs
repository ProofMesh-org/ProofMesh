mod dispatch;
mod live;
mod notices;
mod postgres;

use super::*;
use async_trait::async_trait;
pub(super) use dispatch::SKELETON_HOLES;
pub(super) use notices::{notice_page, policy};

#[async_trait]
pub trait ClusterRepository: Send + Sync {
    async fn health_check(&self) -> Result<(), DataError>;
    async fn maintenance(&self) -> Result<MaintenanceState, DataError>;
    async fn schedule_policy(&self, now: f64) -> Result<SchedulePolicyRecord, DataError>;
    async fn notice_feed(
        &self,
        now: f64,
        query: &NoticeFeedQuery,
    ) -> Result<Vec<SiteNoticeRecord>, DataError>;
    async fn cluster_live_snapshot(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError>;
    /// A reusable database snapshot identity and the time-dependent inputs
    /// from that snapshot. Repositories without a validator bypass response caching.
    async fn leaderboard_revision(
        &self,
        _now: f64,
        _online_window_seconds: f64,
    ) -> Result<Option<(String, ClusterLiveRaw)>, DataError> {
        Ok(None)
    }

    /// Only contributions, task totals and online members are read by the two
    /// leaderboard consumers. Other repositories may use the full projection.
    async fn leaderboard_projection(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.live_projection_with_details(now, online_window_seconds, false, false)
            .await
    }
    /// Compact variant of [`Self::leaderboard_projection`] that may return a
    /// pre-aggregated `session_rollup` instead of cloning every raw session row.
    async fn leaderboard_projection_compact(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.leaderboard_projection(now, online_window_seconds)
            .await
    }
    async fn online_projection(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.live_projection_with_details(now, online_window_seconds, false, false)
            .await
    }
    async fn live_projection(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.live_projection_with_details(now, online_window_seconds, private, true)
            .await
    }
    async fn live_projection_with_details(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
        task_details: bool,
    ) -> Result<ClusterLiveRaw, DataError>;
    /// Compact variant of [`Self::live_projection_with_details`] that may return
    /// a pre-aggregated `session_rollup` instead of cloning every raw session row.
    async fn live_projection_compact(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
        task_details: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.live_projection_with_details(now, online_window_seconds, private, task_details)
            .await
    }

    /// Dispatch queue projection (#416 E): tasks eligible for dispatch under
    /// one verifier backend, with the gateway markers the retired
    /// `_dispatch_candidates` loop read from task_notes.
    async fn dispatch_tasks(&self, backend: &str) -> Result<Vec<DispatchTaskRow>, DataError>;

    /// An explicit empty task selection matches nothing, unlike an absent filter.
    async fn dispatch_tasks_for(
        &self,
        backend: &str,
        task_ids: Option<&[String]>,
    ) -> Result<Vec<DispatchTaskRow>, DataError> {
        let mut tasks = self.dispatch_tasks(backend).await?;
        if let Some(ids) = task_ids {
            tasks.retain(|task| ids.contains(&task.task_id));
        }
        Ok(tasks)
    }

    /// Queue inputs for the selected tasks, read in a single snapshot.
    /// Previews need assembly details and failure history. Claims only need
    /// shared child presence on candidate rows. Skeleton callers need receipts.
    async fn dispatch_read_batch(
        &self,
        task_ids: &[String],
        now: f64,
        include_preview: bool,
        include_holes: bool,
    ) -> Result<DispatchReadBatch, DataError>;

    /// Bounded broadcast/schedule/lease overview backing `GET /api/admin/overview` (#1003).
    async fn broadcasts_overview(&self, now: f64) -> Result<BroadcastOverviewRaw, DataError>;
}

pub(super) async fn maintenance(db: &mut PgConnection) -> Result<MaintenanceState, DataError> {
    Ok(optional(
        db,
        sqlx::query("SELECT enabled,updated_at FROM host_maintenance WHERE singleton=1"),
    )
    .await?
    .unwrap_or_default())
}
