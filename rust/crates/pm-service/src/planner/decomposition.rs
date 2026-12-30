use super::*;

impl<R: PlannerWriteRepository> PlannerWriteService<R> {
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_replan_decomposition(
        &self,
        actor: &PlannerActor,
        target_node_id: &str,
        keep_children: Vec<String>,
        shared_child_ids: Vec<String>,
        children: Vec<ChildNodeSpec>,
        glue_proof: String,
        glue_helpers: String,
        now: f64,
    ) -> Result<serde_json::Value, DomainError> {
        self.execute_replan_decomposition_with_options(
            actor,
            target_node_id,
            keep_children,
            shared_child_ids,
            children,
            glue_proof,
            glue_helpers,
            None,
            None,
            now,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn execute_replan_decomposition_with_options(
        &self,
        actor: &PlannerActor,
        target_node_id: &str,
        keep_children: Vec<String>,
        shared_child_ids: Vec<String>,
        children: Vec<ChildNodeSpec>,
        glue_proof: String,
        glue_helpers: String,
        operation_id: Option<&str>,
        expected_version: Option<i32>,
        now: f64,
    ) -> Result<serde_json::Value, DomainError> {
        if !matches!(actor.role.as_str(), "planner" | "admin") {
            return Err(DomainError::Forbidden("planner role required".into()));
        }
        if expected_version.is_some_and(|v| v <= 0) {
            return Err(DomainError::BadRequest(
                "expected_version must be a positive integer".into(),
            ));
        }
        let input = crate::verifier::ReplanGlueVerifyInput {
            operation: "replan_node".into(),
            actor: actor.clone(),
            agent_id: None,
            instance_session: None,
            now,
            operation_id: operation_id.map(|id| id.trim().to_owned()),
            proposal_id: None,
            proposal_proposer: None,
            target_node_id: target_node_id.to_string(),
            expected_version,
            keep_children: keep_children.clone(),
            shared_child_ids: shared_child_ids.clone(),
            children: children.clone(),
            glue_proof: glue_proof.clone(),
            glue_helpers: glue_helpers.clone(),
        };
        let operation = operation_id
            .map(|id| input.replan_operation(id))
            .transpose()?;
        if let Some(op) = &operation {
            if let Some(result) = self
                .repo
                .replay_replan_decomposition(actor, target_node_id, op)
                .await?
            {
                return Ok(result);
            }
        } else {
            let task_id = self
                .repo
                .node_task_id(target_node_id)
                .await?
                .ok_or_else(|| DomainError::NotFound(target_node_id.to_string()))?;
            self.repo.authorize_task_management(actor, &task_id).await?;
        }

        for (name, ids) in [
            ("keep_children", &keep_children),
            ("shared_child_ids", &shared_child_ids),
        ] {
            let mut seen = BTreeSet::new();
            for id in ids {
                if !seen.insert(id.as_str()) {
                    return Err(DomainError::BadRequest(format!(
                        "duplicate entry {id:?} in {name}"
                    )));
                }
            }
        }
        let total = keep_children.len() + children.len() + shared_child_ids.len();
        if total == 0 || total > 8 {
            return Err(DomainError::BadRequest(
                "replan decomposition requires 1 to 8 children (kept + new/shared)".into(),
            ));
        }
        crate::mcp::skeleton::check_scoped_fragment(&glue_proof, "glue_proof", false)?;
        crate::mcp::skeleton::check_scoped_fragment(&glue_helpers, "glue_helpers", true)?;
        for child in &children {
            crate::mcp::skeleton::check_scoped_fragment(
                &child.statement,
                "child_spec.statement",
                false,
            )?;
            crate::mcp::skeleton::check_child_statement_attributes(
                &child.statement,
                "child_spec.statement",
            )?;
        }

        let Some(verifier) = &self.external_verifier else {
            return Err(DomainError::ServiceUnavailable(
                "trusted external verifier is not configured for replan_node".into(),
            ));
        };
        let (effective_imports, target_version, context_digest) = match verifier
            .verify_replan_glue(input)
            .await?
        {
            crate::verifier::ReplanGlueVerifyOutcome::Passed {
                effective_imports,
                target_version,
                context_digest,
                ..
            } => (effective_imports, target_version, context_digest),
            crate::verifier::ReplanGlueVerifyOutcome::Stale {
                target_status,
                current_version,
            } => {
                return Err(DomainError::Conflict(format!(
                    "node {target_node_id} is {target_status} v{current_version}"
                )));
            }
            crate::verifier::ReplanGlueVerifyOutcome::Pending(payload)
            | crate::verifier::ReplanGlueVerifyOutcome::Rejected(payload) => return Ok(payload),
        };

        self.repo
            .apply_replan_decomposition_with_operation(
                actor,
                &ApplyReplanDecompositionRequest {
                    target_node_id: target_node_id.to_string(),
                    expected_version: Some(expected_version.unwrap_or(target_version)),
                    expected_context_digest: context_digest,
                    keep_children,
                    shared_child_ids,
                    children,
                    glue_proof,
                    glue_helpers,
                    parent_imports: effective_imports,
                    proposal_id: None,
                    reviewer: None,
                    review_note: String::new(),
                    now,
                },
                operation.as_ref(),
            )
            .await
    }
}
