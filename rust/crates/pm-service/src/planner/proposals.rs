use super::*;

impl<R: PlannerWriteRepository> PlannerWriteService<R> {
    pub async fn reject_replan_proposal(
        &self,
        actor: &PlannerActor,
        input: RejectReplanProposalInput,
        now: f64,
    ) -> Result<RejectReplanProposalResult, DomainError> {
        if !matches!(actor.role.as_str(), "planner" | "admin") {
            return Err(DomainError::Forbidden("planner role required".into()));
        }
        if input.review_note.len() > 1024 {
            return Err(DomainError::BadRequest(
                "invalid review_note (maximum 1024 bytes)".into(),
            ));
        }
        if input.small_case.len() > 2048 {
            return Err(DomainError::BadRequest(
                "invalid small_case (maximum 2048 bytes)".into(),
            ));
        }
        if input.counterexample.len() > 2048 {
            return Err(DomainError::BadRequest(
                "invalid counterexample (maximum 2048 bytes)".into(),
            ));
        }
        if [&input.review_note, &input.small_case, &input.counterexample]
            .into_iter()
            .any(|s| contains_proofmesh_secret(s))
        {
            return Err(DomainError::BadRequest(
                "submitted text contains a ProofMesh credential".into(),
            ));
        }
        let note = clean_planner_text(&input.review_note).trim().to_string();
        let small = clean_planner_text(&input.small_case).trim().to_string();
        let ce = clean_planner_text(&input.counterexample).trim().to_string();
        let combined = if !small.is_empty() || !ce.is_empty() {
            if note.is_empty() {
                return Err(DomainError::BadRequest(
                    "review_note must explain the disposition of the evidence".into(),
                ));
            }
            let mut parts = Vec::new();
            if !small.is_empty() {
                parts.push(format!("Small-case check: {small}"));
            }
            if !ce.is_empty() {
                parts.push(format!("Counterexample: {ce}"));
            }
            parts.push(format!("Disposition: {note}"));
            parts.join("\n")
        } else {
            note
        };
        let reviewer = actor.review_member_id()?;
        self.repo
            .reject_replan_proposal(actor, &input.proposal_id, reviewer, &combined, now)
            .await
    }

    pub async fn reject_replan_proposal_for_task(
        &self,
        actor: &PlannerActor,
        expected_task_id: Option<&str>,
        input: RejectReplanProposalInput,
        now: f64,
    ) -> Result<RejectReplanProposalResult, DomainError> {
        if !matches!(actor.role.as_str(), "planner" | "admin") {
            return Err(DomainError::Forbidden("planner role required".into()));
        }
        if let Some(tid) = expected_task_id {
            let proposal = self
                .repo
                .get_replan_proposal(&input.proposal_id)
                .await?
                .ok_or_else(|| DomainError::NotFound(input.proposal_id.clone()))?;
            if proposal.task_id != tid {
                return Err(DomainError::NotFound(input.proposal_id.clone()));
            }
        }
        self.reject_replan_proposal(actor, input, now).await
    }

    pub async fn list_replan_proposals(
        &self,
        task_id: &str,
        status: Option<&str>,
    ) -> Result<Vec<ReplanProposalDetail>, DomainError> {
        if task_id.trim().is_empty() {
            return Err(DomainError::BadRequest("task_id is required".into()));
        }
        if let Some(st) = status {
            if !matches!(st, "PENDING" | "APPROVED" | "REJECTED" | "SUPERSEDED") {
                return Err(DomainError::BadRequest(
                    "status must be PENDING, APPROVED, REJECTED, or SUPERSEDED".into(),
                ));
            }
        }
        self.repo
            .list_replan_proposals_detail(task_id, status)
            .await
    }

    pub async fn approve_replan_proposal(
        &self,
        actor: &PlannerActor,
        expected_task_id: Option<&str>,
        proposal_id: &str,
        review_note: &str,
        now: f64,
    ) -> Result<serde_json::Value, DomainError> {
        if !matches!(actor.role.as_str(), "planner" | "admin") {
            return Err(DomainError::Forbidden("planner role required".into()));
        }
        if proposal_id.trim().is_empty() {
            return Err(DomainError::BadRequest("proposal_id is required".into()));
        }
        if review_note.len() > 1024 {
            return Err(DomainError::BadRequest(
                "invalid review_note (maximum 1024 bytes)".into(),
            ));
        }
        if contains_proofmesh_secret(review_note) {
            return Err(DomainError::BadRequest(
                "submitted text contains a ProofMesh credential".into(),
            ));
        }
        let proposal = self
            .repo
            .get_replan_proposal(proposal_id)
            .await?
            .ok_or_else(|| DomainError::NotFound(proposal_id.to_string()))?;
        if let Some(tid) = expected_task_id {
            if proposal.task_id != tid {
                return Err(DomainError::NotFound(proposal_id.to_string()));
            }
        }
        self.repo
            .authorize_task_management(actor, &proposal.task_id)
            .await?;
        // Refuse before creating a verifier job, even if the proposer changed sessions.
        actor.check_independent_review(&proposal.proposer_member)?;
        if proposal.status != "PENDING" {
            return Err(DomainError::Conflict(format!(
                "replan proposal is no longer pending (current status: {})",
                proposal.status
            )));
        }
        let total = proposal.keep_children.len()
            + proposal.child_specs.len()
            + proposal.shared_child_ids.len();
        if total == 0 || total > 8 {
            return Err(DomainError::BadRequest(
                "proposal must have 1 to 8 children (kept + new/shared)".into(),
            ));
        }
        crate::mcp::skeleton::check_scoped_fragment(&proposal.glue_proof, "glue_proof", false)?;
        crate::mcp::skeleton::check_scoped_fragment(&proposal.glue_helpers, "glue_helpers", true)?;
        for child in &proposal.child_specs {
            validate_entity_id("child_spec.node_id", &child.node_id)?;
            if child.statement.trim().is_empty() {
                return Err(DomainError::BadRequest(
                    "child_spec.statement is required".into(),
                ));
            }
            if !matches!(child.difficulty.as_str(), "hard" | "normal" | "chore") {
                return Err(DomainError::BadRequest(
                    "child_spec.difficulty must be hard, normal, or chore".into(),
                ));
            }
            if let Some(tier) = child.min_tier.as_deref() {
                if !matches!(tier, "S" | "A" | "B" | "C") {
                    return Err(DomainError::BadRequest(
                        "child_spec.min_tier must be S, A, B, or C".into(),
                    ));
                }
            }
            if let Some(tier) = child.preferred_tier.as_deref() {
                if !matches!(tier, "S" | "A" | "B" | "C") {
                    return Err(DomainError::BadRequest(
                        "child_spec.preferred_tier must be S, A, B, or C".into(),
                    ));
                }
            }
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
                "trusted external verifier is not configured for approve_replan_proposal".into(),
            ));
        };
        let (effective_imports, context_digest) = match verifier
            .verify_replan_glue(crate::verifier::ReplanGlueVerifyInput {
                operation: "approve_replan_proposal".into(),
                actor: actor.clone(),
                agent_id: None,
                instance_session: None,
                now,
                operation_id: None,
                proposal_id: Some(proposal.proposal_id.clone()),
                proposal_proposer: (!proposal.proposer_member.trim().is_empty())
                    .then(|| proposal.proposer_member.clone()),
                target_node_id: proposal.target_node_id.clone(),
                expected_version: Some(proposal.target_version),
                keep_children: proposal.keep_children.clone(),
                shared_child_ids: proposal.shared_child_ids.clone(),
                children: proposal.child_specs.clone(),
                glue_proof: proposal.glue_proof.clone(),
                glue_helpers: proposal.glue_helpers.clone(),
            })
            .await?
        {
            crate::verifier::ReplanGlueVerifyOutcome::Passed {
                effective_imports,
                context_digest,
                ..
            } => (effective_imports, context_digest),
            crate::verifier::ReplanGlueVerifyOutcome::Stale {
                target_status,
                current_version,
            } => {
                let marked = self
                    .repo
                    .supersede_stale_replan_proposal(actor, &proposal.proposal_id)
                    .await?;
                let suffix = if marked { "; marked SUPERSEDED" } else { "" };
                return Err(DomainError::Conflict(format!(
                    "proposal {} targeted node version {}, but current node is {} v{}{}",
                    proposal.proposal_id,
                    proposal.target_version,
                    target_status,
                    current_version,
                    suffix
                )));
            }
            crate::verifier::ReplanGlueVerifyOutcome::Pending(payload)
            | crate::verifier::ReplanGlueVerifyOutcome::Rejected(payload) => return Ok(payload),
        };

        let cleaned_note = clean_planner_text(review_note).trim().to_string();
        self.repo
            .apply_replan_decomposition(
                actor,
                &ApplyReplanDecompositionRequest {
                    target_node_id: proposal.target_node_id,
                    expected_version: Some(proposal.target_version),
                    expected_context_digest: context_digest,
                    keep_children: proposal.keep_children,
                    shared_child_ids: proposal.shared_child_ids,
                    children: proposal.child_specs,
                    glue_proof: proposal.glue_proof,
                    glue_helpers: proposal.glue_helpers,
                    parent_imports: effective_imports,
                    proposal_id: Some(proposal.proposal_id),
                    reviewer: actor.member_id.clone(),
                    review_note: cleaned_note,
                    now,
                },
            )
            .await
    }
}
