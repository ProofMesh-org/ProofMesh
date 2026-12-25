//! Prover-facing MCP control-plane repository (`pm-data::repo::nodes::prover_rpc`, `C-064`).
//!
//! The service layer owns JSON decoding, validation, secret screening, wire
//! formatting, and RBAC. The repository owns only typed SQL transactions.

use super::super::{cluster, AccountAdminRepository, PgRepositories};
use crate::DataError;
use async_trait::async_trait;
use pm_domain::{
    DomainError, NoticeFeedQuery, PublishNoticeDbParams, ReplanProposalDetail,
    SchedulePolicyRecord, SiteNoticeRecord,
};

#[async_trait]
pub trait McpProverRepository: Send + Sync {
    async fn publish_global_notice(
        &self,
        params: &PublishNoticeDbParams,
    ) -> Result<SiteNoticeRecord, DataError> {
        let _ = params;
        Err(DataError::Unavailable(
            "MCP prover repository is not wired".into(),
        ))
    }

    async fn revoke_global_notice(
        &self,
        notice_id: i64,
        publisher: &str,
        now: f64,
    ) -> Result<i64, DataError> {
        let _ = (notice_id, publisher, now);
        Err(DataError::Unavailable(
            "MCP prover repository is not wired".into(),
        ))
    }

    async fn list_agent_notices(
        &self,
        query: &NoticeFeedQuery,
        now: f64,
    ) -> Result<(Vec<SiteNoticeRecord>, SchedulePolicyRecord), DataError> {
        let _ = (query, now);
        Err(DataError::Unavailable(
            "MCP prover repository is not wired".into(),
        ))
    }

    async fn acknowledge_global_notice(
        &self,
        notice_id: i64,
        member: &str,
        now: f64,
    ) -> Result<(), DataError> {
        let _ = (notice_id, member, now);
        Err(DataError::Unavailable(
            "MCP prover repository is not wired".into(),
        ))
    }

    async fn list_replan_proposals(
        &self,
        task_id: &str,
        status: Option<&str>,
    ) -> Result<Vec<ReplanProposalDetail>, DataError> {
        let _ = (task_id, status);
        Err(DataError::Unavailable(
            "MCP replan repository is not wired".into(),
        ))
    }

    async fn insert_replan_proposal(
        &self,
        req: &pm_domain::ProposeReplanRequest,
    ) -> Result<serde_json::Value, pm_domain::DomainError> {
        let _ = req;
        Err(pm_domain::DomainError::ServiceUnavailable(
            "MCP replan repository is not wired".into(),
        ))
    }
}

#[async_trait]
impl McpProverRepository for PgRepositories {
    async fn publish_global_notice(
        &self,
        params: &PublishNoticeDbParams,
    ) -> Result<SiteNoticeRecord, DataError> {
        <Self as AccountAdminRepository>::publish_global_notice(self, params).await
    }

    async fn revoke_global_notice(
        &self,
        notice_id: i64,
        publisher: &str,
        now: f64,
    ) -> Result<i64, DataError> {
        <Self as AccountAdminRepository>::revoke_global_notice(self, notice_id, publisher, now)
            .await
    }

    async fn list_agent_notices(
        &self,
        query: &NoticeFeedQuery,
        now: f64,
    ) -> Result<(Vec<SiteNoticeRecord>, SchedulePolicyRecord), DataError> {
        let mut tx = if query.record_delivery
            && query.audience == "agent"
            && query.member.as_deref().is_some_and(|id| !id.is_empty())
        {
            self.pool.begin_read_write().await?
        } else {
            self.pool.begin_read_only().await?
        };
        let result = cluster::notice_page(&mut tx, now, query).await?;
        tx.commit().await?;
        Ok(result)
    }

    async fn acknowledge_global_notice(
        &self,
        notice_id: i64,
        member: &str,
        now: f64,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let result = sqlx::query(
            "UPDATE global_receipts
             SET acknowledged_at = COALESCE(acknowledged_at, $1)
             WHERE notice_id = $2 AND member = $3",
        )
        .bind(now)
        .bind(notice_id)
        .bind(member)
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() == 0 {
            return Err(DataError::Conflict(
                "notice has not been delivered to this member".into(),
            ));
        }
        tx.commit().await?;
        Ok(())
    }

    async fn list_replan_proposals(
        &self,
        task_id: &str,
        status: Option<&str>,
    ) -> Result<Vec<ReplanProposalDetail>, DataError> {
        super::super::planner::replanning::proposals::list_replan_proposals_detail(
            self, task_id, status,
        )
        .await
        .map_err(|e| match e {
            DomainError::BadRequest(m) => DataError::InvalidInput(m),
            DomainError::Forbidden(m) => DataError::Forbidden(m),
            DomainError::NotFound(m) => DataError::NotFound(m),
            DomainError::Conflict(m) => DataError::Conflict(m),
            DomainError::ServiceUnavailable(m) => DataError::Unavailable(m),
            other => DataError::Query(other.to_string()),
        })
    }

    async fn insert_replan_proposal(
        &self,
        req: &pm_domain::ProposeReplanRequest,
    ) -> Result<serde_json::Value, pm_domain::DomainError> {
        crate::repo::planner::replanning::proposals::insert_replan_proposal(self, req).await
    }
}
