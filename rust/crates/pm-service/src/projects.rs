//! Shared policy for the opt-in project API. The repository rechecks the
//! project-local scope inside every transaction, including receipt replays.
use crate::{
    auth::{AuthContext, ReadRoute},
    planner::AdminSettingsService,
};
use async_trait::async_trait;
use pm_data::{ProjectRepository, RuntimeSettingsRepository};
use pm_domain::{projects::ProjectAction, DomainError};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

#[async_trait]
pub trait ProjectApi: Send + Sync {
    async fn execute(
        &self,
        auth: &AuthContext,
        project: &str,
        action: ProjectAction,
    ) -> Result<Value, DomainError>;
}

pub struct ProjectService<R> {
    repo: R,
    settings: Arc<AdminSettingsService<R>>,
    lease_ttl: Duration,
}

impl<R> ProjectService<R> {
    pub fn new(repo: R, settings: Arc<AdminSettingsService<R>>, lease_ttl: Duration) -> Self {
        Self {
            repo,
            settings,
            lease_ttl,
        }
    }
}

#[async_trait]
impl<R: ProjectRepository + RuntimeSettingsRepository> ProjectApi for ProjectService<R> {
    async fn execute(
        &self,
        auth: &AuthContext,
        project: &str,
        action: ProjectAction,
    ) -> Result<Value, DomainError> {
        use ProjectAction::*;
        auth.authorize(ReadRoute::Tasks)?;
        let actor = auth
            .member_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| DomainError::Forbidden("named_member_required".into()))?;
        if matches!(
            action,
            Create { .. } | Bind(..) | CreateWork(_) | Review(..)
        ) {
            auth.to_planner_actor()?;
        }
        action.validate(project)?;
        if matches!(action, Create { .. } | CreateWork(_))
            && !auth.is_host_admin()
            && !self.settings.planner_permission().await?.value
        {
            return Err(DomainError::Forbidden("planner_creation_disabled".into()));
        }
        self.repo
            .project_action(project, actor, &action, self.lease_ttl)
            .await
    }
}
