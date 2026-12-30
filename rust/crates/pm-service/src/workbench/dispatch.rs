use super::*;
use pm_data::ClusterRepository;

impl<R: TaskRepository + ClusterRepository> WorkbenchService<R> {
    /// Cross-task dispatch queue for `GET /api/dispatch/queue` (#416 E).
    ///
    /// Task gating (schedule permits, catalogue pause, required_tags subset)
    /// happens here; candidate selection, ranking and the response envelope
    /// live in [`crate::dispatch`].
    pub async fn dispatch_queue(
        &self,
        auth: &AuthContext,
        now: f64,
        query: &crate::dispatch::DispatchQuery,
        backend: &str,
    ) -> Result<Value, DomainError> {
        self.dispatch_queue_for_snapshot(auth, now, query, backend, &self.tier_snapshot())
            .await
    }

    /// The host pins the generation before selecting a member-specific
    /// singleflight key. A concurrent reload must not change that decision.
    pub async fn dispatch_queue_for_snapshot(
        &self,
        auth: &AuthContext,
        now: f64,
        query: &crate::dispatch::DispatchQuery,
        backend: &str,
        tier_snapshot: &TierSnapshot,
    ) -> Result<Value, DomainError> {
        auth.authorize(ReadRoute::DispatchQueue)?;
        let (tier, bundles) = self
            .dispatch_inputs(auth, now, query, backend, true, tier_snapshot)
            .await?;
        Ok(crate::dispatch::build_dispatch_queue(
            &bundles,
            &tier,
            query,
            self.evidence.as_ref(),
            &tier_snapshot.config,
            backend,
        ))
    }

    pub(crate) async fn dispatch_candidates(
        &self,
        auth: &AuthContext,
        now: f64,
        query: &crate::dispatch::DispatchQuery,
        backend: &str,
        tier_snapshot: &TierSnapshot,
    ) -> Result<Vec<pm_domain::ClaimCandidate>, DomainError> {
        // MCP authorizes the claim itself. Prover instance sessions cannot read the
        // dashboard, so keep this path internal and never return its preview.
        let (tier, bundles) = self
            .dispatch_inputs(auth, now, query, backend, false, tier_snapshot)
            .await?;
        Ok(crate::dispatch::claim_candidates(
            &bundles,
            &tier,
            query,
            self.evidence.as_ref(),
            &tier_snapshot.config,
        ))
    }

    async fn dispatch_inputs(
        &self,
        auth: &AuthContext,
        now: f64,
        query: &crate::dispatch::DispatchQuery,
        backend: &str,
        include_preview: bool,
        tier_snapshot: &TierSnapshot,
    ) -> Result<(String, Vec<crate::dispatch::DispatchTaskBundle>), DomainError> {
        let schedule = self
            .repo
            .schedule_policy(now)
            .await
            .map_err(DataError::into_domain)?;
        let caller_tier = tier_snapshot
            .config
            .tier_for(&query.model_id, auth.member_id.as_deref());
        let skeleton_caller = matches!(caller_tier.as_str(), "C" | "U");
        let tasks = self
            .repo
            .dispatch_tasks_for(backend, query.task_ids.as_deref())
            .await
            .map_err(DataError::into_domain)?;
        let mut selected_tasks = Vec::new();
        for task in tasks {
            if query.exclude_task_ids.iter().any(|id| id == &task.task_id) {
                continue;
            }
            if !crate::dispatch::schedule_permits(&schedule, &task.task_id) {
                continue;
            }
            if !query.required_tags.is_empty()
                && !query
                    .required_tags
                    .iter()
                    .all(|tag| task.tags.iter().any(|existing| existing == tag))
            {
                continue;
            }
            selected_tasks.push(task);
        }
        let task_ids: Vec<String> = selected_tasks
            .iter()
            .map(|task| task.task_id.clone())
            .collect();
        let mut batch = self
            .repo
            .dispatch_read_batch(&task_ids, now, include_preview, skeleton_caller)
            .await
            .map_err(DataError::into_domain)?;
        let mut bundles = Vec::with_capacity(selected_tasks.len());
        for task in selected_tasks {
            bundles.push(crate::dispatch::DispatchTaskBundle {
                nodes: batch.nodes.remove(&task.task_id).unwrap_or_default(),
                failures: batch.failures.remove(&task.task_id).unwrap_or_default(),
                cache_families: batch
                    .cache_families
                    .remove(&task.task_id)
                    .unwrap_or_default(),
                holes: batch.holes.remove(&task.task_id).unwrap_or_default(),
                task,
            });
        }
        Ok((caller_tier, bundles))
    }
}
