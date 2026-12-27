use super::redact::redact;
use super::{verifiers, LiveService};
use crate::auth::{AuthContext, ReadRoute};
use pm_data::{ClusterRepository, DataError};
use pm_domain::{DomainError, SchedulePolicyRecord};
use serde_json::{json, Value};

impl<R: ClusterRepository, S> LiveService<R, S> {
    pub async fn broadcasts_overview(&self, now: f64) -> Result<Value, DomainError> {
        let raw = self
            .repo
            .broadcasts_overview(now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(verifiers::project_broadcasts_overview(raw, &self.secrets))
    }

    pub async fn site_notices(
        &self,
        auth: &AuthContext,
        now: f64,
        site_only: bool,
        audience_filter: Option<&str>,
    ) -> Result<Value, DomainError> {
        self.authorize(
            auth,
            if site_only {
                ReadRoute::SiteNotices
            } else {
                ReadRoute::Notices
            },
        )?;
        let audience = if site_only { "human" } else { "agent" };
        if audience_filter.is_some_and(|a| a != audience) {
            return Err(DomainError::BadRequest(
                "invalid audience for notice feed".into(),
            ));
        }
        self.notice_page(auth, now, site_only, None, None).await
    }

    pub async fn notice_page(
        &self,
        auth: &AuthContext,
        now: f64,
        site_only: bool,
        after_id: Option<&str>,
        unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        self.authorize(
            auth,
            if site_only {
                ReadRoute::SiteNotices
            } else {
                ReadRoute::Notices
            },
        )?;
        let unread_only = match unread.unwrap_or("0") {
            "1" => true,
            "0" => false,
            _ => return Err(DomainError::BadRequest("unread must be 0 or 1".into())),
        };
        let cursor = after_id
            .unwrap_or("0")
            .parse::<i64>()
            .ok()
            .filter(|v| *v >= 0)
            .ok_or_else(|| DomainError::BadRequest("invalid cursor".into()))?;
        let audience = if site_only { "human" } else { "agent" };
        self.notice_feed(
            now,
            pm_domain::NoticeFeedQuery {
                audience: audience.into(),
                public_only: !auth.authenticated(),
                latest: site_only && after_id.is_none(),
                after_id: cursor,
                unread_only,
                member: auth.member_id.clone(),
                record_delivery: false,
            },
        )
        .await
    }

    pub async fn prover_broadcasts(&self, agent_id: &str, now: f64) -> Result<Value, DomainError> {
        self.notice_feed(
            now,
            pm_domain::NoticeFeedQuery {
                audience: "agent".into(),
                public_only: false,
                latest: true,
                after_id: 0,
                unread_only: true,
                member: Some(agent_id.into()),
                record_delivery: true,
            },
        )
        .await
    }

    async fn notice_feed(
        &self,
        now: f64,
        query: pm_domain::NoticeFeedQuery,
    ) -> Result<Value, DomainError> {
        let site_only = query.audience == "human";
        let mut entries = self
            .repo
            .notice_feed(now, &query)
            .await
            .map_err(DataError::into_domain)?;
        let cursor = entries.iter().map(|n| n.id).max().unwrap_or(query.after_id);
        if !site_only {
            entries.sort_by_key(|n| n.id)
        }
        let notices: Vec<_> = entries
            .into_iter()
            .map(|n| {
                json!({
                    "id": n.id, "body": n.body, "level": n.level, "action": n.action,
                    "task_id": n.task_id, "starts_at": n.starts_at, "expires_at": n.expires_at,
                    "deadline": n.deadline,
                })
            })
            .collect();
        let mut result = json!({"notices":notices,"next_cursor":cursor});
        if !site_only {
            result["schedule"] = schedule(
                &self
                    .repo
                    .schedule_policy(now)
                    .await
                    .map_err(DataError::into_domain)?,
            );
        }
        redact(&mut result, &self.secrets);
        Ok(result)
    }
}

pub(super) fn schedule(policy: &SchedulePolicyRecord) -> Value {
    if policy.generation == 0 {
        json!({"generation":0,"mode":"normal","task_id":null,"deadline":null})
    } else {
        json!(policy)
    }
}
