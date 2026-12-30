use super::*;

impl<R: PlannerWriteRepository> PlannerWriteService<R> {
    /// Verify that `node_id` exists and belongs to `task_id`, matching
    /// `proofmesh/server.py:1362-1364` (`404` when missing or mismatched).
    pub async fn verify_node_in_task(
        &self,
        task_id: &str,
        node_id: &str,
    ) -> Result<(), DomainError> {
        match self.repo.node_task_id(node_id).await? {
            Some(actual) if actual == task_id => Ok(()),
            _ => Err(DomainError::NotFound(node_id.to_string())),
        }
    }

    pub async fn set_node_guidance(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        guidance: &str,
        expected: Option<&pm_domain::GuidanceBaseline>,
    ) -> Result<SetNodeGuidanceResult, DomainError> {
        if guidance.len() > 4096 {
            return Err(DomainError::BadRequest(
                "invalid guidance (maximum 4096 bytes)".into(),
            ));
        }
        let cleaned = clean_planner_text(guidance);
        self.repo
            .set_node_guidance(actor, node_id, &cleaned, expected)
            .await
    }

    pub async fn set_node_routing(
        &self,
        actor: &PlannerActor,
        input: SetNodeRoutingInput,
    ) -> Result<SetNodeRoutingResult, DomainError> {
        let difficulty = match input.difficulty.as_deref() {
            None => None,
            Some(d) => Some(validate_node_difficulty(d)?),
        };
        let min_tier = match &input.min_tier {
            None => None,
            Some(opt) => Some(validate_model_tier("min_tier", opt.as_deref())?),
        };
        let preferred_tier = match &input.preferred_tier {
            None => None,
            Some(opt) => Some(validate_model_tier("preferred_tier", opt.as_deref())?),
        };

        self.repo
            .set_node_routing(&SetNodeRoutingDbParams {
                actor: actor.clone(),
                node_id: input.node_id,
                difficulty,
                min_tier,
                preferred_tier,
            })
            .await
    }

    pub async fn set_node_dispatch(
        &self,
        actor: &PlannerActor,
        input: SetNodeDispatchInput,
        now: f64,
    ) -> Result<SetNodeDispatchResult, DomainError> {
        let mut unique_ids = Vec::new();
        let mut seen = BTreeSet::new();
        for raw in &input.node_ids {
            let id = validate_entity_id("node_id", raw)?;
            if seen.insert(id.clone()) {
                unique_ids.push(id);
            }
        }
        if unique_ids.is_empty() || unique_ids.len() > 50 {
            return Err(DomainError::BadRequest("provide 1 to 50 node IDs".into()));
        }
        let category = validate_pause_category(&input.category)?;
        if input.reason.len() > 512 {
            return Err(DomainError::BadRequest(
                "invalid reason (maximum 512 bytes)".into(),
            ));
        }
        let reason = clean_planner_text(&input.reason);
        let actor_label = actor
            .member_id
            .clone()
            .unwrap_or_else(|| actor.role.clone());
        self.repo
            .set_node_dispatch(&SetNodeDispatchDbParams {
                actor: actor.clone(),
                node_ids: unique_ids,
                paused: input.paused,
                reason,
                category,
                force_release: input.force_release,
                expected_lease_epoch: input.expected_lease_epoch,
                actor_label,
                now,
            })
            .await
    }

    pub async fn force_release_node(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        reason: &str,
        expected_lease_epoch: Option<i32>,
        now: f64,
    ) -> Result<ForceReleaseNodeResult, DomainError> {
        if reason.len() > 4096 {
            return Err(DomainError::BadRequest(
                "invalid reason (maximum 4096 bytes)".into(),
            ));
        }
        self.repo
            .force_release_node(actor, node_id, reason, expected_lease_epoch, now)
            .await
    }

    pub async fn resolve_failure_aggregate(
        &self,
        actor: &PlannerActor,
        aggregate_id: i64,
        reason: &str,
        now: f64,
    ) -> Result<ResolveFailureAggregateResult, DomainError> {
        if aggregate_id < 1 {
            return Err(DomainError::BadRequest(
                "aggregate_id must be positive".into(),
            ));
        }
        if reason.len() > 512 {
            return Err(DomainError::BadRequest(
                "invalid reason (maximum 512 bytes)".into(),
            ));
        }
        self.repo
            .resolve_failure_aggregate(actor, aggregate_id, &clean_planner_text(reason), now)
            .await
    }

    /// Review a count counterexample attached to the active node version (`C-012` / `C-064`).
    pub async fn review_count_counterexample(
        &self,
        actor: &PlannerActor,
        req: &ReviewCountCounterexampleRequest,
    ) -> Result<ReviewCountCounterexampleResult, DomainError> {
        if !matches!(actor.role.as_str(), "planner" | "admin") {
            return Err(DomainError::Forbidden("planner role required".into()));
        }
        let node_id = req.node_id.trim();
        if node_id.is_empty() {
            return Err(DomainError::BadRequest("node_id is required".into()));
        }
        if req.failure_id <= 0 {
            return Err(DomainError::BadRequest(
                "failure_id must be a positive integer".into(),
            ));
        }
        let cleaned = clean_planner_text(&req.review_note);
        let trimmed = cleaned.trim();
        if trimmed.is_empty() || trimmed.len() > 2048 {
            return Err(DomainError::BadRequest(
                "review_note must be non-empty and at most 2048 bytes".into(),
            ));
        }
        if contains_proofmesh_secret(trimmed) {
            return Err(DomainError::BadRequest(
                "submitted text contains a ProofMesh credential".into(),
            ));
        }
        let normalized = ReviewCountCounterexampleRequest {
            node_id: node_id.to_string(),
            failure_id: req.failure_id,
            confirm: req.confirm,
            review_note: trimmed.to_string(),
            now: req.now,
        };
        self.repo
            .review_count_counterexample(actor, &normalized)
            .await
    }
}
