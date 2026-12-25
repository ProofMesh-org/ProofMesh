//! Shared policy for the opt-in project API. The repository rechecks the
//! project-local scope inside every transaction, including receipt replays.
use crate::{
    auth::{AuthContext, ReadRoute},
    planner::AdminSettingsService,
};
use async_trait::async_trait;
use pm_data::{ProjectRepository, RuntimeSettingsRepository};
use pm_domain::{
    projects::{ProjectAction, ProjectPage},
    DomainError,
};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

#[async_trait]
pub trait ProjectApi: Send + Sync {
    async fn list_projects(
        &self,
        auth: &AuthContext,
        page: ProjectPage,
    ) -> Result<Value, DomainError>;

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
    guard_ttl: Option<Duration>,
    on_delivery_submitted: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl<R> ProjectService<R> {
    pub fn new(
        repo: R,
        settings: Arc<AdminSettingsService<R>>,
        lease_ttl: Duration,
        guard_ttl: Option<Duration>,
    ) -> Self {
        Self {
            repo,
            settings,
            lease_ttl,
            guard_ttl,
            on_delivery_submitted: None,
        }
    }

    pub fn with_on_delivery_submitted(mut self, callback: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.on_delivery_submitted = Some(callback);
        self
    }
}

fn member(auth: &AuthContext) -> Result<&str, DomainError> {
    auth.authorize(ReadRoute::Tasks)?;
    auth.member_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| DomainError::Forbidden("named_member_required".into()))
}

fn reader(auth: &AuthContext) -> Result<Option<&str>, DomainError> {
    auth.authorize(ReadRoute::ProjectsRead)?;
    if !auth.authenticated() {
        return Ok(None);
    }
    auth.member_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .map(Some)
        .ok_or_else(|| DomainError::Forbidden("named_member_required".into()))
}

#[async_trait]
impl<R: ProjectRepository + RuntimeSettingsRepository> ProjectApi for ProjectService<R> {
    async fn list_projects(
        &self,
        auth: &AuthContext,
        page: ProjectPage,
    ) -> Result<Value, DomainError> {
        self.repo.list_projects(reader(auth)?, &page).await
    }

    async fn execute(
        &self,
        auth: &AuthContext,
        project: &str,
        action: ProjectAction,
    ) -> Result<Value, DomainError> {
        use ProjectAction::*;
        let actor = if action.is_read() {
            reader(auth)?
        } else if matches!(action, ForceReleaseDispatchGuard { .. }) {
            auth.authorize(ReadRoute::Tasks)?;
            if auth.instance_enabled.is_some() || !auth.is_host_admin() {
                return Err(DomainError::Forbidden("admin_required".into()));
            }
            Some(
                auth.member_id
                    .as_deref()
                    .filter(|id| !id.is_empty())
                    .unwrap_or("host_admin"),
            )
        } else {
            let actor = member(auth)?;
            if matches!(
                action,
                Create { .. } | Bind(..) | CreateWork(_) | Review(..) | RecordKnowledge(_)
            ) {
                auth.to_planner_actor()?;
            }
            Some(actor)
        };
        action.validate(project)?;
        if matches!(action, Create { .. } | CreateWork(_))
            && !auth.is_host_admin()
            && !self.settings.planner_permission().await?.value
        {
            return Err(DomainError::Forbidden("planner_creation_disabled".into()));
        }
        let result = self
            .repo
            .project_action(project, actor, &action, self.lease_ttl, self.guard_ttl)
            .await?;
        if matches!(action, Submit(..)) {
            if let Some(notify) = &self.on_delivery_submitted {
                notify();
            }
        }
        Ok(result)
    }
}
