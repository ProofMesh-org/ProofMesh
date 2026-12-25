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

pub type DeliverySubmittedHook = Arc<dyn Fn(&str) + Send + Sync>;

pub struct ProjectService<R> {
    repo: R,
    settings: Arc<AdminSettingsService<R>>,
    lease_ttl: Duration,
    guard_ttl: Option<Duration>,
    on_delivery_submitted: Option<DeliverySubmittedHook>,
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

    pub fn with_on_delivery_submitted(mut self, callback: DeliverySubmittedHook) -> Self {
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
        let actor = if matches!(action, Roster) {
            // Roster exposes linked GitHub identities: always require an
            // authenticated named member (project membership checked in repo, `SEAM-05`).
            Some(member(auth)?)
        } else if action.is_read() {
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
                notify(project);
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_data::DataError;
    use pm_domain::projects::Submission;
    use pm_domain::RuntimeSettingRecord;
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct StubProjectRepo;

    #[async_trait]
    impl ProjectRepository for StubProjectRepo {
        async fn list_projects(
            &self,
            _member: Option<&str>,
            _page: &ProjectPage,
        ) -> Result<Value, DomainError> {
            Ok(json!({ "projects": [] }))
        }

        async fn project_action(
            &self,
            project: &str,
            _actor: Option<&str>,
            _action: &ProjectAction,
            _lease_ttl: Duration,
            _guard_ttl: Option<Duration>,
        ) -> Result<Value, DomainError> {
            Ok(json!({ "ok": true, "project": project }))
        }
    }

    #[async_trait]
    impl RuntimeSettingsRepository for StubProjectRepo {
        async fn read_runtime_setting(
            &self,
            _name: &str,
        ) -> Result<Option<RuntimeSettingRecord>, DataError> {
            Ok(None)
        }

        async fn read_runtime_settings(
            &self,
            _names: &[&str],
        ) -> Result<BTreeMap<String, RuntimeSettingRecord>, DataError> {
            Ok(BTreeMap::new())
        }

        async fn save_runtime_setting_cas(
            &self,
            name: &str,
            expected_version: i64,
            value: &str,
        ) -> Result<RuntimeSettingRecord, DataError> {
            Ok(RuntimeSettingRecord {
                name: name.into(),
                value_json: value.into(),
                version: expected_version + 1,
            })
        }
    }

    #[tokio::test]
    async fn delivery_submitted_callback_receives_exact_project_id_only_on_submit() {
        let woken = Arc::new(Mutex::new(Vec::<String>::new()));
        let woken_cb = woken.clone();
        let settings = Arc::new(AdminSettingsService::new(StubProjectRepo, true));
        let svc = ProjectService::new(StubProjectRepo, settings, Duration::from_secs(60), None)
            .with_on_delivery_submitted(Arc::new(move |project_id: &str| {
                woken_cb.lock().unwrap().push(project_id.to_owned());
            }));
        let auth = AuthContext {
            member_id: Some("alice".into()),
            roles: BTreeSet::from(["prover".into()]),
            primary_role: Some("prover".into()),
            ..Default::default()
        };

        // Non-submit action does not wake delivery bridges.
        svc.execute(&auth, "alpha", ProjectAction::Inspect)
            .await
            .unwrap();
        assert!(woken.lock().unwrap().is_empty());

        // Submit wakes with the exact project id.
        let submission = Submission {
            work_version: 1,
            lease_epoch: 1,
            request_id: "req-1".into(),
            kind: "lean_proof".into(),
            input_fingerprint: "fp-1".into(),
            config_sha256: "a".repeat(64),
            evidence_level: "l1".into(),
            content: "theorem demo : True := trivial".into(),
        };
        svc.execute(
            &auth,
            "beta_lane",
            ProjectAction::Submit("work-1".into(), submission),
        )
        .await
        .unwrap();
        assert_eq!(*woken.lock().unwrap(), vec!["beta_lane".to_string()]);
    }
}
