use super::*;

impl<R: NodeWriteRepository + McpProverRepository> McpService<R> {
    /// Dispatch a single JSON-RPC 2.0 MCP message.
    pub async fn dispatch(&self, session: &McpSession, message: &Value, now: f64) -> McpOutcome {
        let Some(obj) = message.as_object() else {
            return rpc_error(Value::Null, -32600, "Invalid Request");
        };
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return rpc_error(Value::Null, -32600, "Invalid Request");
        }
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return rpc_error(Value::Null, -32600, "Invalid Request");
        };
        let Some(rpc_id) = obj.get("id") else {
            return McpOutcome::NotificationAccepted;
        };
        if !valid_rpc_id(rpc_id) {
            return rpc_error(Value::Null, -32600, "Invalid request id");
        }
        let rpc_id = rpc_id.clone();

        if session.is_verifier_role() {
            return rpc_error(rpc_id, -32003, "verifier role cannot access MCP");
        }

        let params = match obj.get("params") {
            None => Value::Object(Default::default()),
            Some(v) if v.is_object() => v.clone(),
            Some(_) => return rpc_error(rpc_id, -32602, "Expected object params"),
        };

        match method {
            "initialize" => self.handle_initialize(session, rpc_id, &params),
            "ping" => rpc_ok(rpc_id, json!({})),
            "tools/list" => self.handle_tools_list(session, rpc_id),
            "tools/call" => self.handle_tools_call(session, rpc_id, &params, now).await,
            _ => rpc_error(rpc_id, -32601, "Method not found"),
        }
    }

    fn handle_initialize(&self, session: &McpSession, rpc_id: Value, params: &Value) -> McpOutcome {
        let requested = params.get("protocolVersion").and_then(Value::as_str);
        let negotiated = requested
            .filter(|v| MCP_PROTOCOL_VERSIONS.contains(v))
            .unwrap_or(MCP_PROTOCOL_VERSIONS[0]);
        let mut instructions = Vec::new();
        if let Some(ref agent_id) = session.auth.agent_id {
            instructions.push(format!(
                "Use your assigned agent_id for Prover tools: {agent_id}"
            ));
        }
        if !session.handoff_only {
            instructions.push(DECOMPOSITION_GUIDANCE.to_string());
            if (session.is_instance() || session.auth.member_id.is_some())
                && session.research_work_id.is_none()
            {
                instructions.push(
                    "At MCP session start and whenever the actual model changes, call \
                     report_presence with the actual model_id and harness."
                        .to_string(),
                );
            }
        }
        let mut result = json!({
            "protocolVersion": negotiated,
            "capabilities": {"tools": {"listChanged": true}},
            "serverInfo": {"name": "ProofMesh", "version": HOST_VERSION},
        });
        if !instructions.is_empty() {
            result["instructions"] = Value::String(instructions.join("\n"));
        }
        rpc_ok(rpc_id, result)
    }

    fn handle_tools_list(&self, session: &McpSession, rpc_id: Value) -> McpOutcome {
        let exploration = if session.is_instance() {
            ExplorationDiscovery::Disabled
        } else {
            session.exploration
        };
        let role = session.discovery_role();
        let names = tools_for_role(
            role,
            session.allow_agent_approve_replan,
            exploration,
            session.can_create_tasks(),
        );
        let tools: Vec<Value> = names
            .into_iter()
            .map(|name| tool_schema::definition(name, session, &self.config.routing))
            .collect();
        rpc_ok(rpc_id, json!({"tools": tools}))
    }

    async fn handle_tools_call(
        &self,
        session: &McpSession,
        rpc_id: Value,
        params: &Value,
        now: f64,
    ) -> McpOutcome {
        let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
            return rpc_error(rpc_id, -32602, "Unknown tool or invalid arguments");
        };
        let args = match params.get("arguments") {
            None => Value::Object(Default::default()),
            Some(v) if v.is_object() => v.clone(),
            Some(_) => return rpc_error(rpc_id, -32602, "Unknown tool or invalid arguments"),
        };
        if !is_known_tool(tool_name) {
            return rpc_error(rpc_id, -32602, "Unknown tool or invalid arguments");
        }

        // Strict RBAC / delegation boundaries matching `proofmesh/rpc.py:444-462`.
        if session.is_instance() && !is_prover_tool(tool_name) {
            return rpc_error(
                rpc_id,
                -32003,
                "instance credential restricted to Prover tools",
            );
        }
        if session.handoff_only {
            let valid_handoff = tool_name == "list_exploration"
                || (tool_name == "publish_exploration"
                    && args.get("category").and_then(Value::as_str) == Some("handoff")
                    && args.get("epoch").and_then(Value::as_i64) == session.research_epoch);
            if !valid_handoff {
                return rpc_error(
                    rpc_id,
                    -32003,
                    "former lease permits only reading its decisions and final handoff",
                );
            }
        }
        if let Some(work_id) = session.research_work_id {
            if tool_name != "get_decomposition_guide"
                && (!is_scoped_research_tool(tool_name)
                    || args.get("work_id").and_then(Value::as_i64) != Some(work_id))
            {
                return rpc_error(
                    rpc_id,
                    -32003,
                    "delegated credential restricted to its work item",
                );
            }
            if tool_name == "apply_exploration_candidate"
                && matches!(args.get("epoch"), None | Some(Value::Null))
            {
                return rpc_error(
                    rpc_id,
                    -32003,
                    "delegated execution requires its lease epoch",
                );
            }
        }
        let primary_role = session.auth.primary_role.as_deref().unwrap_or("");
        if is_admin_tool(tool_name) && primary_role != "admin" {
            return rpc_error(rpc_id, -32003, "admin role required");
        }
        if is_planner_tool(tool_name) && !matches!(primary_role, "planner" | "admin") {
            return rpc_error(rpc_id, -32003, "planner role required");
        }
        if tool_name == "create_task" && !session.can_create_tasks() {
            return rpc_error(rpc_id, -32003, "planner task creation disabled by host");
        }
        if tool_name == "review_replan_proposal"
            && !session.allow_agent_approve_replan
            && !matches!(primary_role, "planner" | "admin")
        {
            return rpc_error(
                rpc_id,
                -32003,
                "review_replan_proposal requires human approval via Web Console under the current Host approval policy",
            );
        }

        // Per-tool granularity routing: cold domains & unmigrated tools transparently fall back.
        // The host validates and stores structured checkpoints, including notes and helpers.
        let host_checkpoint = tool_name == "save_checkpoint"
            && ["partial_code", "helpers", "note", "tokens_used"]
                .iter()
                .any(|key| args.get(*key).is_some());
        if host_checkpoint
            || (tool_name != "search_toolkit_catalog"
                && self.config.routing.route(tool_name) == McpToolRoute::FallbackPython)
        {
            return McpOutcome::FallbackPython {
                tool_name: tool_name.to_string(),
            };
        }

        match self
            .execute_native_tool(session, tool_name, &args, now)
            .await
        {
            Err(NativeToolError::RequiresUpstream) => McpOutcome::FallbackPython {
                tool_name: tool_name.to_string(),
            },
            Ok(payload) => tool_ok(rpc_id, &payload),
            Err(NativeToolError::Rpc(code, msg)) => rpc_error(rpc_id, code, msg),
            Err(NativeToolError::Domain(err)) => {
                // Internal errors may carry storage/provider detail; log it
                // and keep the MCP tool error a stable machine-readable code
                // (#807 review). Business errors keep their validated text.
                if let DomainError::Internal(detail) = &err {
                    tracing::error!(target: "proofmesh.mcp", error = %detail, "internal MCP tool error");
                    tool_error(rpc_id, "internal_error")
                } else {
                    tool_error(rpc_id, err.to_string())
                }
            }
        }
    }

    async fn execute_native_tool(
        &self,
        session: &McpSession,
        tool_name: &str,
        args: &Value,
        now: f64,
    ) -> Result<Value, NativeToolError> {
        if let Some(result) = prover_tools::execute(self, session, tool_name, args, now).await? {
            return Ok(result);
        }
        if matches!(
            tool_name,
            "list_tasks"
                | "get_task_summary"
                | "get_merged_proof"
                | "get_leaderboard"
                | "get_task_credits"
                | "get_dispatch_queue"
                | "get_cluster_verifiers"
                | "create_task"
                | "update_task_policy"
                | "set_node_guidance"
                | "set_node_routing"
                | "set_node_dispatch"
                | "force_release_node"
                | "resolve_failure_aggregate"
                | "replan_node"
                | "review_count_counterexample"
                | "review_replan_proposal"
        ) {
            let backend = self.config.planner_tools.as_ref().ok_or_else(|| {
                NativeToolError::Domain(DomainError::ServiceUnavailable(
                    "native planner tools are not configured".into(),
                ))
            })?;
            return backend
                .call(session, tool_name, args, now)
                .await
                .map_err(NativeToolError::Domain);
        }
        match tool_name {
            "claim_node" => {
                let node_id = required_str(args, "node_id")?;
                let agent_id = resolve_agent_id(session, args)?;
                let member_key = session
                    .auth
                    .member_id
                    .clone()
                    .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
                let is_planner = session.auth.planner() && !session.is_instance();
                let force_takeover = optional_bool(args, "force_takeover")?.unwrap_or(false);
                if force_takeover && !is_planner {
                    return Err(NativeToolError::Domain(DomainError::Forbidden(
                        "planner role required for force_takeover".into(),
                    )));
                }
                let custom_ttl = optional_positive_f64(args, "lease_ttl_seconds")?;
                let lease_ttl_seconds = if is_planner {
                    custom_ttl.unwrap_or(PLANNER_DEFAULT_LEASE_TTL_SECONDS)
                } else {
                    self.config.default_lease_ttl_seconds
                };
                let initial_activity_ttl_seconds = if is_planner {
                    lease_ttl_seconds
                } else {
                    self.config.initial_activity_ttl_seconds
                };
                let model = optional_present_str(args, "model_id")?.unwrap_or("unknown");
                let allowed_tiers = self
                    .config
                    .model_tiers
                    .eligible_minima(&session.auth, model)?;
                let (model_family, harness, harness_version) =
                    bounds::claim_attribution_fields(args)?;
                let lease = self
                    .repo
                    .claim_node(&ClaimNodeRequest {
                        node_id: node_id.to_string(),
                        agent_id,
                        member_key,
                        model_id: model.into(),
                        allowed_tiers,
                        model_family,
                        harness,
                        harness_version,
                        lease_ttl_seconds,
                        initial_activity_ttl_seconds,
                        now,
                        force_takeover,
                        planner_override: is_planner,
                        max_active_leases_per_member: if is_planner {
                            None
                        } else {
                            self.config.max_active_leases_per_member
                        },
                    })
                    .await
                    .map_err(DataError::into_domain)?;
                let mut payload = json!(lease);
                annotate_empty_checkpoint(&mut payload);
                self.annotate_handoffs(session, std::slice::from_mut(&mut payload))
                    .await;
                Ok(payload)
            }
            "claim_next_node" => {
                let agent_id = resolve_agent_id(session, args)?;
                let member_key = session
                    .auth
                    .member_id
                    .clone()
                    .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
                let mut task_ids = match args.get("task_ids") {
                    None | Some(Value::Null) => None,
                    Some(_) => Some(optional_str_list(args, "task_ids")?),
                };
                if args.get("task_id").is_some_and(|value| !value.is_null()) {
                    let task_id = required_str(args, "task_id")?;
                    match &mut task_ids {
                        Some(ids) => ids.retain(|id| id == task_id),
                        None => task_ids = Some(vec![task_id.to_string()]),
                    }
                }
                let model = optional_present_str(args, "model_id")?.unwrap_or("unknown");
                let allowed_tiers = self
                    .config
                    .model_tiers
                    .eligible_minima(&session.auth, model)?;
                let (model_family, harness, harness_version) =
                    bounds::claim_attribution_fields(args)?;
                let lease = self
                    .repo
                    .claim_next_node(&ClaimNextNodeRequest {
                        task_ids,
                        agent_id,
                        member_key,
                        model_id: model.into(),
                        allowed_tiers,
                        model_family,
                        harness,
                        harness_version,
                        lease_ttl_seconds: self.config.default_lease_ttl_seconds,
                        initial_activity_ttl_seconds: self.config.initial_activity_ttl_seconds,
                        now,
                        max_active_leases_per_member: if session.auth.planner()
                            && !session.is_instance()
                        {
                            None
                        } else {
                            self.config.max_active_leases_per_member
                        },
                    })
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(match lease {
                    Some(lease) => {
                        let mut reply = json!(lease);
                        annotate_empty_checkpoint(&mut reply);
                        self.annotate_handoffs(session, std::slice::from_mut(&mut reply))
                            .await;
                        reply["dispatched"] = json!(true);
                        reply
                    }
                    None => json!({
                        "node_id": null,
                        "claimed": false,
                        "dispatched": false,
                        "reason": "no claimable open nodes"
                    }),
                })
            }
            "renew_lease" => {
                let node_id = required_str(args, "node_id")?;
                let agent_id = resolve_agent_id(session, args)?;
                let lease_epoch = optional_i32(args, "lease_epoch")?;
                let is_planner = session.auth.planner() && !session.is_instance();
                let custom_ttl = optional_positive_f64(args, "lease_ttl_seconds")?;
                let lease_ttl_seconds = if is_planner {
                    custom_ttl.unwrap_or(PLANNER_DEFAULT_LEASE_TTL_SECONDS)
                } else {
                    self.config.default_lease_ttl_seconds
                };
                let status = self
                    .repo
                    .renew_lease(&RenewLeaseRequest {
                        node_id: node_id.to_string(),
                        agent_id,
                        lease_epoch,
                        lease_ttl_seconds,
                        now,
                        planner_override: is_planner,
                    })
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(json!(status))
            }
            "get_lease_status" => {
                let node_id = required_str(args, "node_id")?;
                let agent_id = if args.get("agent_id").is_some() || session.is_instance() {
                    Some(resolve_agent_id(session, args)?)
                } else {
                    None
                };
                let status = self
                    .repo
                    .get_lease_status(node_id, agent_id.as_deref(), now)
                    .await
                    .map_err(DataError::into_domain)?
                    .ok_or_else(|| DomainError::NotFound(format!("node {node_id}")))?;
                Ok(json!(status))
            }
            "list_open_nodes" => {
                let task_id = required_str(args, "task_id")?;
                let items = self
                    .repo
                    .list_open_nodes(task_id, now)
                    .await
                    .map_err(DataError::into_domain)?;
                let mut nodes: Vec<_> = items.into_iter().map(|item| json!(item)).collect();
                self.annotate_handoffs(session, &mut nodes).await;
                Ok(json!({"task_id": task_id, "nodes": nodes}))
            }
            "list_active_leases" => {
                let member = session
                    .auth
                    .member_id
                    .as_deref()
                    .or_else(|| optional_str(args, "member_id"))
                    .ok_or_else(|| {
                        DomainError::BadRequest("authenticated member identity required".into())
                    })?;
                let leases = self
                    .repo
                    .list_active_leases(member, now)
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(json!({"member_id": member, "leases": leases}))
            }
            "save_checkpoint" => {
                let node_id = required_str(args, "node_id")?;
                let agent_id = resolve_agent_id(session, args)?;
                let member_key = session
                    .auth
                    .member_id
                    .clone()
                    .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
                let checkpoint_code = args
                    .get("checkpoint")
                    .or_else(|| args.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                bounds::check_checkpoint_code(&checkpoint_code)?;
                let release = args
                    .get("release")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let lease_epoch = optional_i32(args, "lease_epoch")?;
                let expected_version = optional_i32(args, "version")?;
                let submission_id = optional_str(args, "submission_id").map(str::to_string);
                validate_paired_submission(lease_epoch, submission_id.as_deref(), false)?;
                let (input_tokens, output_tokens, total_tokens) = validate_token_usage(
                    optional_i64(args, "tokens_used")?,
                    optional_i64(args, "input_tokens")?,
                    optional_i64(args, "output_tokens")?,
                )?;
                let request_digest = submission_id
                    .as_ref()
                    .map(|_| canonical_digest("save_checkpoint", args));
                // Computed before the request moves `checkpoint_code`.
                let empty_saved_code = checkpoint_code.trim().is_empty();
                let outcome = self
                    .repo
                    .save_checkpoint(&SaveCheckpointRequest {
                        node_id: node_id.to_string(),
                        agent_id,
                        member_key,
                        lease_epoch,
                        expected_version,
                        checkpoint_code,
                        release,
                        input_tokens,
                        output_tokens,
                        total_tokens,
                        submission_id,
                        request_digest,
                        now,
                    })
                    .await
                    .map_err(DataError::into_domain)?;
                let mut reply = json!(outcome);
                if empty_saved_code {
                    reply["checkpoint_warning"] = json!(EMPTY_CHECKPOINT_WARNING);
                }
                Ok(reply)
            }
            "report_failure" => {
                let node_id = required_str(args, "node_id")?;
                let agent_id = resolve_agent_id(session, args)?;
                let member_key = session
                    .auth
                    .member_id
                    .clone()
                    .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
                let failure_class = required_str(args, "failure_class")?;
                if !FAILURE_CLASSES.contains(&failure_class) {
                    return Err(DomainError::BadRequest("invalid failure_class".into()).into());
                }
                let lease_epoch = optional_i32(args, "lease_epoch")?;
                let expected_version = optional_i32(args, "version")?;
                let release = args.get("release").and_then(Value::as_bool).unwrap_or(true);
                let submission_id = optional_str(args, "submission_id").map(str::to_string);
                if let Some(ep) = lease_epoch {
                    if ep < 1 {
                        return Err(DomainError::BadRequest(
                            "lease_epoch must be the positive integer returned by claim".into(),
                        )
                        .into());
                    }
                }
                if let Some(ref sid) = submission_id {
                    validate_paired_submission(lease_epoch, Some(sid.as_str()), true)?;
                }
                let (input_tokens, output_tokens, total_tokens) = validate_token_usage(
                    optional_i64(args, "tokens_used")?,
                    optional_i64(args, "input_tokens")?,
                    optional_i64(args, "output_tokens")?,
                )?;
                let request_digest = submission_id
                    .as_ref()
                    .map(|_| canonical_digest("report_failure", args));
                let ev = bounds::parse_failure_evidence(args)?;
                let outcome = self
                    .repo
                    .report_failure(&ReportFailureRequest {
                        node_id: node_id.to_string(),
                        agent_id,
                        member_key,
                        model_family: ev.model_family,
                        lease_epoch,
                        expected_version,
                        failure_class: failure_class.to_string(),
                        strategy_fingerprint: ev.strategy_fingerprint,
                        tried_approach: ev.tried_approach,
                        lean_error_digest: ev.lean_error_digest,
                        verifiable_fact: ev.verifiable_fact,
                        recommended_action: ev.recommended_action,
                        compiler_fact: sanitize_compiler_observation(args, "compiler_fact")?,
                        compiler_digest: sanitize_compiler_observation(args, "compiler_digest")?,
                        input_tokens,
                        output_tokens,
                        total_tokens,
                        release,
                        submission_id,
                        request_digest,
                        now,
                    })
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(json!(outcome))
            }
            "verify_draft" | "submit_proof" => {
                self.execute_verification_enqueue(session, tool_name, args, now)
                    .await
            }
            "get_verification_job" => {
                let job_id = required_str(args, "job_id")?;
                let job = self
                    .repo
                    .get_verification_job(job_id, now)
                    .await
                    .map_err(DataError::into_domain)?
                    .ok_or_else(|| DomainError::NotFound(format!("verification job {job_id}")))?;
                authorize_verification_job(session, &job)?;
                Ok(verification_job_payload(&job))
            }
            "submit_skeleton" => {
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
                    optional_str(args, "default_difficulty").unwrap_or("chore");
                let keep_fallback = optional_str(args, "keep_fallback").unwrap_or("rollback");
                if !matches!(keep_fallback, "rollback" | "open") {
                    return Err(DomainError::BadRequest(
                        "keep_fallback must be rollback or open".into(),
                    )
                    .into());
                }
                let keep_hole = optional_str(args, "keep_hole");
                if keep_hole.is_none() && keep_fallback != "rollback" {
                    return Err(DomainError::BadRequest(
                        "kept lease options require keep_hole".into(),
                    )
                    .into());
                }
                let imports = validate_module_names(&optional_str_list(args, "imports")?)?;
                let request_digest = canonical_digest("submit_skeleton", args);
                let id_prefix = format!("micro_{}", &request_digest[..16]);
                let mut expanded =
                    expand_skeleton(skeleton_proof, default_difficulty, &imports, &id_prefix)?;
                check_scoped_fragment(&expanded.glue, "skeleton_proof", false)?;
                for child in &expanded.children {
                    check_scoped_fragment(&child.statement, "skeleton hole", false)?;
                }

                if let Some(deps_val) = args.get("hole_dependencies").filter(|v| !v.is_null()) {
                    let Some(deps_map) = deps_val.as_object() else {
                        return Err(DomainError::BadRequest(
                            "hole_dependencies must be an object".into(),
                        )
                        .into());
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
                        .iter_mut()
                        .find(|c| c.hole_name.as_deref() == Some(target_hole))
                    else {
                        return Err(DomainError::BadRequest(
                            "keep_hole must name a hole in this skeleton".into(),
                        )
                        .into());
                    };
                    child.difficulty = "hard".into();
                    keep_child_id = Some(child.node_id.clone());
                }

                let (input_tokens, output_tokens, total_tokens) = validate_token_usage(
                    optional_i64(args, "tokens_used")?,
                    optional_i64(args, "input_tokens")?,
                    optional_i64(args, "output_tokens")?,
                )?;
                let outcome = self
                    .repo
                    .commit_decomposition(&CommitDecompositionRequest {
                        operation: "submit_skeleton".into(),
                        parent_node_id: node_id.to_string(),
                        agent_id,
                        member_key,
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
                        max_active_leases_per_member: if session.auth.planner()
                            && !session.is_instance()
                        {
                            None
                        } else {
                            self.config.max_active_leases_per_member
                        },
                        lease_ttl_seconds: self.config.default_lease_ttl_seconds,
                        initial_activity_ttl_seconds: self.config.initial_activity_ttl_seconds,
                        input_tokens,
                        output_tokens,
                        total_tokens,
                        submission_id: Some(submission_id),
                        request_digest: Some(request_digest),
                        now,
                    })
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(json!(outcome))
            }
            "submit_refinement" => {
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
                let total = children.len() + shared_child_ids.len();
                if !(2..=4).contains(&total) {
                    return Err(DomainError::BadRequest(
                        "a refinement requires 2 to 4 total child hypotheses".into(),
                    )
                    .into());
                }
                if children.iter().any(|c| c.min_tier.is_some()) && !session.auth.planner() {
                    return Err(NativeToolError::Rpc(
                        -32003,
                        "setting min_tier requires a task planner".into(),
                    ));
                }
                let imports = validate_module_names(&optional_str_list(args, "imports")?)?;
                let lease_epoch = optional_i32(args, "lease_epoch")?;
                let submission_id = optional_str(args, "submission_id").map(str::to_string);
                validate_paired_submission(lease_epoch, submission_id.as_deref(), false)?;
                let request_digest = submission_id
                    .as_ref()
                    .map(|_| canonical_digest("submit_refinement", args));
                let (input_tokens, output_tokens, total_tokens) = validate_token_usage(
                    optional_i64(args, "tokens_used")?,
                    optional_i64(args, "input_tokens")?,
                    optional_i64(args, "output_tokens")?,
                )?;
                let outcome = self
                    .repo
                    .commit_decomposition(&CommitDecompositionRequest {
                        operation: "submit_refinement".into(),
                        parent_node_id: node_id.to_string(),
                        agent_id,
                        member_key,
                        lease_epoch,
                        expected_version: optional_i32(args, "version")?,
                        glue_proof: glue_proof.to_string(),
                        glue_helpers: helpers.to_string(),
                        parent_imports: imports,
                        children,
                        shared_child_ids,
                        keep_child_id: None,
                        keep_fallback: "rollback".into(),
                        allowed_tiers: Vec::new(),
                        max_active_leases_per_member: if session.auth.planner()
                            && !session.is_instance()
                        {
                            None
                        } else {
                            self.config.max_active_leases_per_member
                        },
                        lease_ttl_seconds: self.config.default_lease_ttl_seconds,
                        initial_activity_ttl_seconds: self.config.initial_activity_ttl_seconds,
                        input_tokens,
                        output_tokens,
                        total_tokens,
                        submission_id,
                        request_digest,
                        now,
                    })
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(json!(outcome))
            }
            "post_note" => {
                let task_id = required_str(args, "task_id")?;
                let content = required_str(args, "content")?;
                if content.len() > 4096 {
                    return Err(
                        DomainError::BadRequest("note content exceeds 4096 bytes".into()).into(),
                    );
                }
                let kind = optional_str(args, "kind").unwrap_or("proof_idea");
                if !NOTE_KINDS.contains(&kind) {
                    return Err(DomainError::BadRequest("invalid note kind".into()).into());
                }
                if kind == "planner_broadcast" && !session.auth.planner() {
                    return Err(NativeToolError::Rpc(
                        -32003,
                        "planner role required for planner_broadcast".into(),
                    ));
                }
                let author_member = session
                    .auth
                    .member_id
                    .clone()
                    .unwrap_or_else(|| "host".into());
                let author_role = session
                    .auth
                    .primary_role
                    .clone()
                    .unwrap_or_else(|| "prover".into());
                let authority = if session.auth.planner() {
                    "planner"
                } else {
                    "member"
                };
                let note = self
                    .repo
                    .post_note(&PostNoteRequest {
                        task_id: task_id.to_string(),
                        node_id: optional_str(args, "node_id").map(str::to_string),
                        author_member,
                        author_role,
                        kind: kind.to_string(),
                        authority: authority.to_string(),
                        content: content.to_string(),
                        now,
                    })
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(json!(note))
            }
            "list_notes" => {
                let task_id = required_str(args, "task_id")?;
                let after_note_id = optional_i64(args, "after_note_id")?.unwrap_or(0).max(0);
                let limit = optional_i64(args, "limit")?.unwrap_or(50).clamp(1, 200);
                let kind = optional_str(args, "kind");
                if kind.is_some_and(|k| !NOTE_KINDS.contains(&k)) {
                    return Err(DomainError::BadRequest("invalid note kind".into()).into());
                }
                let notes = self
                    .repo
                    .list_notes(&ListNotesQuery {
                        task_id: task_id.to_string(),
                        node_id: optional_str(args, "node_id").map(str::to_string),
                        kind: kind.map(str::to_string),
                        after_note_id,
                        limit,
                    })
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(json!({"task_id": task_id, "notes": notes}))
            }
            "report_presence" => {
                let member_key = session.auth.member_id.clone().ok_or_else(|| {
                    DomainError::BadRequest("authenticated member required for presence".into())
                })?;
                let model_id = normalize_model_id(required_str(args, "model_id")?)?;
                let harness = normalize_harness(required_str(args, "harness")?)?;
                let role = session
                    .auth
                    .primary_role
                    .clone()
                    .unwrap_or_else(|| "prover".into());
                let roles: Vec<String> = session.auth.roles.iter().cloned().collect();
                self.repo
                    .report_presence(&ReportPresenceRequest {
                        member_key: member_key.clone(),
                        role,
                        roles,
                        harness: harness.clone(),
                        model_id: model_id.clone(),
                        last_action: "report_presence".into(),
                        now,
                    })
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(json!({
                    "ok": true,
                    "member_id": member_key,
                    "model_id": model_id,
                    "harness": harness,
                    "recorded_at": now,
                }))
            }
            "get_task_overview" => {
                reject_embedded_credentials(args)?;
                let task_id = validate_task_id(required_str(args, "task_id")?)?;
                let bundle = self
                    .repo
                    .get_task_overview_bundle(task_id, now)
                    .await
                    .map_err(DataError::into_domain)?
                    .ok_or_else(|| DomainError::NotFound(format!("task {task_id}")))?;
                let index = self
                    .config
                    .signature_index
                    .for_task(&bundle.task.trusted_module_versions)
                    .ok_or(NativeToolError::RequiresUpstream)?;
                let verification_job_access = self
                    .verification_job_access_for_overview(session, &bundle)
                    .await;
                Ok(build_task_overview_payload(
                    &bundle,
                    self.config.import_evidence.as_ref(),
                    index,
                    &verification_job_access,
                    now,
                ))
            }
            "get_allowed_import_signatures" => {
                reject_embedded_credentials(args)?;
                let task_id = validate_task_id(required_str(args, "task_id")?)?;
                let module_name = optional_present_str(args, "module_name")?;
                let offset = optional_i64(args, "offset")?.unwrap_or(0);
                let scope = self
                    .repo
                    .get_task_scope(task_id)
                    .await
                    .map_err(DataError::into_domain)?
                    .ok_or_else(|| DomainError::NotFound(format!("task {task_id}")))?;
                let index = self
                    .config
                    .signature_index
                    .for_task(&scope.trusted_module_versions)
                    .ok_or(NativeToolError::RequiresUpstream)?;
                index
                    .page(
                        &scope.allowed_imports,
                        &scope.module_name,
                        module_name,
                        offset,
                    )
                    .map_err(signature_error_to_native)
            }
            "search_task_imports" => {
                reject_embedded_credentials(args)?;
                let task_id = validate_task_id(required_str(args, "task_id")?)?;
                let query = required_str(args, "query")?;
                let limit = optional_i64(args, "limit")?.unwrap_or(DEFAULT_RESULTS);
                let module_prefix = optional_present_str(args, "module_prefix")?;
                let offset = optional_i64(args, "offset")?.unwrap_or(0);
                let scope = self
                    .repo
                    .get_task_scope(task_id)
                    .await
                    .map_err(DataError::into_domain)?
                    .ok_or_else(|| DomainError::NotFound(format!("task {task_id}")))?;
                let index = self
                    .config
                    .signature_index
                    .for_task(&scope.trusted_module_versions)
                    .ok_or(NativeToolError::RequiresUpstream)?;
                index
                    .search(
                        &scope.allowed_imports,
                        &scope.module_name,
                        query,
                        limit,
                        module_prefix,
                        offset,
                    )
                    .map_err(signature_error_to_native)
            }
            "search_toolkit_catalog" => match self.toolkit_catalog_search(args).await? {
                ToolkitSearchOutcome::Local(result) => Ok(result),
                ToolkitSearchOutcome::RequiresUpstream => Err(NativeToolError::RequiresUpstream),
            },
            "search_verified_lemmas" => self
                .search_verified_lemmas(args)
                .await
                .map_err(NativeToolError::Domain),
            _ => Err(NativeToolError::Domain(DomainError::Internal(format!(
                "tool {tool_name} is not wired natively"
            )))),
        }
    }
}
