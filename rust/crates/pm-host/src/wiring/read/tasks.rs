use super::*;

impl<R, S> RegistryService<R, S>
where
    R: Clone + AuthRepository + TaskRepository + ClusterRepository + Send + Sync + 'static,
    S: SystemRepository + Send + Sync + 'static,
{
    pub(super) async fn coalesced_list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        auth.authorize(ReadRoute::Tasks)?;
        if query.managed_only && !auth.planner() {
            return Err(DomainError::Forbidden("planner role required".into()));
        }
        let managed_member = if query.managed_only && !auth.roles.contains("admin") {
            auth.member_id.clone()
        } else {
            None
        };
        let key = TasksCoalesceKey {
            managed_member: managed_member.clone(),
            ready_only: query.ready_only,
        };
        let shared_auth;
        let (load_auth, load_query) = if managed_member.is_some() {
            (auth, query)
        } else {
            shared_auth = AuthContext {
                member_id: None,
                roles: BTreeSet::from(["prover".to_string()]),
                primary_role: Some("prover".to_string()),
                ..Default::default()
            };
            (
                &shared_auth,
                TaskQuery {
                    managed_only: false,
                    ready_only: query.ready_only,
                },
            )
        };
        let (tasks, _) = self
            .tasks_coalescer
            .get_or_load(
                key,
                self.registry
                    .workbench
                    .list_tasks(load_auth, now, load_query),
            )
            .await?;
        Ok(tasks)
    }

    pub(super) async fn coalesced_dispatch_queue(
        &self,
        auth: &AuthContext,
        now: f64,
        query: &pm_service::dispatch::DispatchQuery,
    ) -> Result<Value, DomainError> {
        auth.authorize(ReadRoute::DispatchQueue)?;
        let backend = self.registry.live.runtime()?.backend;
        let tier_snapshot = self.registry.live.tier_snapshot();
        let personal_member = auth.member_id.as_deref().and_then(|member_id| {
            self.member_overrides
                .has_personal_override(&tier_snapshot, member_id)
                .then(|| member_id.to_owned())
        });
        let shared_auth;
        let load_auth = if personal_member.is_some() {
            auth
        } else {
            shared_auth = AuthContext {
                member_id: None,
                roles: BTreeSet::from(["prover".to_string()]),
                primary_role: Some("prover".to_string()),
                ..Default::default()
            };
            &shared_auth
        };
        let key = DispatchCoalesceKey {
            tier_digest: tier_snapshot.digest.clone(),
            personal_member,
            backend: backend.clone(),
            model_family: query.model_family.clone(),
            model_id: query.model_id.clone(),
            required_tags: query.required_tags.clone(),
            limit: query.limit,
            ready_only: query.ready_only,
            task_ids: query.task_ids.clone(),
            exclude_task_ids: query.exclude_task_ids.clone(),
            preferred_task_id: query.preferred_task_id.clone(),
        };
        let (payload, _) = self
            .dispatch_coalescer
            .get_or_load(
                key,
                self.registry.workbench.dispatch_queue_for_snapshot(
                    load_auth,
                    now,
                    query,
                    &backend,
                    &tier_snapshot,
                ),
            )
            .await?;
        Ok(payload)
    }
}
