use super::super::*;

impl<R: NodeWriteRepository + McpProverRepository> McpService<R> {
    pub(super) async fn handle_submit_skeleton(
        &self,
        session: &McpSession,
        args: &Value,
        clock: DispatchClock,
    ) -> Result<(Value, bool), NativeToolError> {
        if !self.config.native_decomposition {
            return Err(DomainError::ServiceUnavailable(
                "native decomposition requires PostgreSQL and background tasks".into(),
            )
            .into());
        }
        let Some(verifier) = &self.config.external_verifier else {
            return Err(DomainError::ServiceUnavailable(
                "trusted external verifier is not configured for submit_skeleton".into(),
            )
            .into());
        };
        let node_id = required_str(args, "node_id")?;
        let skeleton_proof = required_str(args, "skeleton_proof")?;
        let agent_id = resolve_agent_id(session, args)?;
        let member_key = session
            .auth
            .member_id
            .clone()
            .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
        let lease_epoch = optional_i32(args, "lease_epoch")?;
        let submission_id = optional_str(args, "submission_id").map(str::to_string);
        validate_paired_submission(lease_epoch, submission_id.as_deref(), true)?;
        let lease_epoch = lease_epoch.unwrap();
        let submission_id = submission_id.unwrap();
        let helpers = optional_str(args, "helpers").unwrap_or("");
        check_scoped_fragment(helpers, "helpers", true)?;
        let default_difficulty =
            optional_nonempty_str(args, "default_difficulty")?.unwrap_or("chore");
        let keep_fallback = optional_nonempty_str(args, "keep_fallback")?.unwrap_or("rollback");
        if !matches!(keep_fallback, "rollback" | "open") {
            return Err(
                DomainError::BadRequest("keep_fallback must be rollback or open".into()).into(),
            );
        }
        if args.get("keep_child_id").is_some_and(|v| !v.is_null()) {
            return Err(DomainError::BadRequest(
                "keep_child_id is only valid for decompose_node(mode=\"refinement\")".into(),
            )
            .into());
        }
        let keep_hole = optional_nonempty_str(args, "keep_hole")?;
        if keep_hole.is_none() && keep_fallback != "rollback" {
            return Err(
                DomainError::BadRequest("kept lease options require keep_hole".into()).into(),
            );
        }
        let submitted_imports = if args.get("imports").is_some_and(|v| !v.is_null()) {
            Some(validate_module_names(&optional_str_list(args, "imports")?)?)
        } else {
            None
        };
        let imports = submitted_imports.clone().unwrap_or_default();
        let request_digest = canonical_digest("submit_skeleton", args);
        let id_prefix = format!("micro_{}", &request_digest[..16]);
        let mut expanded =
            expand_skeleton(skeleton_proof, default_difficulty, &imports, &id_prefix)?;
        check_scoped_fragment(&expanded.glue, "skeleton_proof", false)?;
        for child in &expanded.children {
            check_scoped_fragment(&child.statement, "skeleton hole", false)?;
            check_child_statement_attributes(&child.statement, "skeleton hole")?;
        }

        if let Some(deps_val) = args.get("hole_dependencies").filter(|v| !v.is_null()) {
            let Some(deps_map) = deps_val.as_object() else {
                return Err(
                    DomainError::BadRequest("hole_dependencies must be an object".into()).into(),
                );
            };
            let hole_names: BTreeMap<String, usize> = expanded
                .children
                .iter()
                .enumerate()
                .filter_map(|(idx, c)| c.hole_name.clone().map(|h| (h, idx)))
                .collect();
            for (hole, dep_list) in deps_map {
                let Some(&idx) = hole_names.get(hole.as_str()) else {
                    return Err(DomainError::BadRequest(
                        "hole_dependencies contains an unknown hole name".into(),
                    )
                    .into());
                };
                let wrapper = json!({"deps": dep_list});
                expanded.children[idx].depends_on = optional_str_list(&wrapper, "deps")?;
            }
        }

        let mut keep_child_id = None;
        if let Some(target_hole) = keep_hole {
            let Some(child) = expanded
                .children
                .iter()
                .find(|c| c.hole_name.as_deref() == Some(target_hole))
            else {
                return Err(DomainError::BadRequest(
                    "keep_hole must name a hole in this skeleton".into(),
                )
                .into());
            };
            // The first-proof gate must see the original difficulty. Resolve
            // legacy kept-hole routing only after checking the task policy.
            keep_child_id = Some(child.node_id.clone());
        }

        let (input_tokens, output_tokens, total_tokens) = validate_token_usage(
            optional_i64(args, "tokens_used")?,
            optional_i64(args, "input_tokens")?,
            optional_i64(args, "output_tokens")?,
        )?;
        let max_active_leases_per_member = if keep_child_id.is_some() {
            self.config.active_lease_limit(session, &member_key).await
        } else {
            None
        };
        let commit_req = CommitDecompositionRequest {
            operation: "submit_skeleton".into(),
            parent_node_id: node_id.to_string(),
            agent_id,
            member_key,
            authenticated_member: session.auth.member_id.clone(),
            authenticated_admin: !session.is_instance() && session.auth.is_host_admin(),
            lease_epoch: Some(lease_epoch),
            expected_version: optional_i32(args, "version")?,
            glue_proof: expanded.glue,
            glue_helpers: helpers.to_string(),
            parent_imports: imports,
            children: expanded.children,
            shared_child_ids: Vec::new(),
            keep_child_id,
            keep_fallback: keep_fallback.to_string(),
            allowed_tiers: Vec::new(),
            max_active_leases_per_member,
            lease_ttl_seconds: self.config.default_lease_ttl_seconds,
            initial_activity_ttl_seconds: self.config.initial_activity_ttl_seconds,
            input_tokens,
            output_tokens,
            total_tokens,
            submission_id: Some(submission_id),
            request_digest: Some(request_digest.clone()),
            now: clock.now(),
        };
        match verifier
            .dispatch_mcp_decomposition(crate::verifier::McpDecompositionDispatchInput {
                commit_req,
                submitted_imports,
                authenticated_member: session.auth.member_id.clone(),
                instance_session: session.instance_session.clone(),
                primary_role: session.auth.primary_role.clone(),
                explicit_submission: true,
                request_digest,
                auth: session.auth.clone(),
                model_tiers: self.config.model_tiers.clone(),
            })
            .await?
        {
            crate::verifier::McpDecompositionOutcome::Committed {
                outcome,
                did_commit,
            } => Ok((json!(outcome), did_commit)),
            crate::verifier::McpDecompositionOutcome::Rejected(payload) => Ok((payload, false)),
        }
    }

    pub(super) async fn handle_submit_refinement(
        &self,
        session: &McpSession,
        args: &Value,
        clock: DispatchClock,
    ) -> Result<(Value, bool), NativeToolError> {
        if !self.config.native_decomposition {
            return Err(DomainError::ServiceUnavailable(
                "native decomposition requires PostgreSQL and background tasks".into(),
            )
            .into());
        }
        let Some(verifier) = &self.config.external_verifier else {
            return Err(DomainError::ServiceUnavailable(
                "trusted external verifier is not configured for submit_refinement".into(),
            )
            .into());
        };
        let node_id = required_str(args, "node_id")?;
        let glue_proof = required_str(args, "glue_proof")?;
        let helpers = optional_str(args, "helpers").unwrap_or("");
        check_scoped_fragment(glue_proof, "glue_proof", false)?;
        check_scoped_fragment(helpers, "helpers", true)?;
        let agent_id = resolve_agent_id(session, args)?;
        let member_key = session
            .auth
            .member_id
            .clone()
            .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
        let children = parse_child_specs(args)?;
        let shared_child_ids = optional_str_list(args, "shared_child_ids")?;
        let keep_child_id = parse_refinement_keep_child_id(args, &children, &shared_child_ids)?;
        let total = children.len() + shared_child_ids.len();
        // Enforce transport bounds here and site policy after receipt replay.
        if !(1..=8).contains(&total) {
            return Err(DomainError::BadRequest(
                "REFLECTOR_FANOUT: supply up to 8 children, normally at least 2".into(),
            )
            .into());
        }
        if children.iter().any(|c| c.min_tier.is_some()) && !session.auth.planner() {
            return Err(NativeToolError::Rpc(
                -32003,
                "setting min_tier requires a task planner".into(),
            ));
        }
        let submitted_imports = if args.get("imports").is_some_and(|v| !v.is_null()) {
            Some(validate_module_names(&optional_str_list(args, "imports")?)?)
        } else {
            None
        };
        let imports = submitted_imports.clone().unwrap_or_default();
        let lease_epoch = optional_i32(args, "lease_epoch")?;
        let submission_id = optional_str(args, "submission_id").map(str::to_string);
        validate_paired_submission(lease_epoch, submission_id.as_deref(), false)?;
        let explicit_submission = lease_epoch.is_some();
        let request_digest = canonical_digest("submit_refinement", args);
        let (input_tokens, output_tokens, total_tokens) = validate_token_usage(
            optional_i64(args, "tokens_used")?,
            optional_i64(args, "input_tokens")?,
            optional_i64(args, "output_tokens")?,
        )?;
        let max_active_leases_per_member = if keep_child_id.is_some() {
            self.config.active_lease_limit(session, &member_key).await
        } else {
            None
        };
        let commit_req = CommitDecompositionRequest {
            operation: "submit_refinement".into(),
            parent_node_id: node_id.to_string(),
            agent_id,
            member_key,
            authenticated_member: session.auth.member_id.clone(),
            authenticated_admin: !session.is_instance() && session.auth.is_host_admin(),
            lease_epoch,
            expected_version: optional_i32(args, "version")?,
            glue_proof: glue_proof.to_string(),
            glue_helpers: helpers.to_string(),
            parent_imports: imports,
            children,
            shared_child_ids,
            keep_child_id,
            keep_fallback: "rollback".into(),
            allowed_tiers: Vec::new(),
            max_active_leases_per_member,
            lease_ttl_seconds: self.config.default_lease_ttl_seconds,
            initial_activity_ttl_seconds: self.config.initial_activity_ttl_seconds,
            input_tokens,
            output_tokens,
            total_tokens,
            submission_id,
            request_digest: explicit_submission.then(|| request_digest.clone()),
            now: clock.now(),
        };
        match verifier
            .dispatch_mcp_decomposition(crate::verifier::McpDecompositionDispatchInput {
                commit_req,
                submitted_imports,
                authenticated_member: session.auth.member_id.clone(),
                instance_session: session.instance_session.clone(),
                primary_role: session.auth.primary_role.clone(),
                explicit_submission,
                request_digest,
                auth: session.auth.clone(),
                model_tiers: self.config.model_tiers.clone(),
            })
            .await?
        {
            crate::verifier::McpDecompositionOutcome::Committed {
                outcome,
                did_commit,
            } => Ok((json!(outcome), did_commit)),
            crate::verifier::McpDecompositionOutcome::Rejected(payload) => Ok((payload, false)),
        }
    }
}
