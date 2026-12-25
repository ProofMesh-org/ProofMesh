mod initialize;
mod presence;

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

        // Lightweight protocol liveness (#1093): in-memory TTL only, zero PG writes.
        // Never forwards params as identity metadata (ping cannot alter model/harness).
        if matches!(method, "initialize" | "ping" | "tools/list") {
            self.note_mcp_activity(session, method, None, now);
        }

        match method {
            "initialize" => initialize::reply(session, rpc_id, &params),
            "ping" => rpc_ok(rpc_id, json!({})),
            "tools/list" => {
                self.touch_mcp_presence(session, "tools/list", None, now)
                    .await;
                self.handle_tools_list(session, rpc_id)
            }
            "tools/call" => self.handle_tools_call(session, rpc_id, &params, now).await,
            _ => rpc_error(rpc_id, -32601, "Method not found"),
        }
    }

    fn handle_tools_list(&self, session: &McpSession, rpc_id: Value) -> McpOutcome {
        let role = if session.is_instance() {
            "prover"
        } else {
            session.discovery_role()
        };
        let names = tools_for_role(
            role,
            session.allow_agent_approve_replan,
            session.can_create_tasks(),
        );
        let tools: Vec<Value> = names
            .into_iter()
            .map(|name| tool_schema::definition(name, session))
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

        let primary_role = session.auth.primary_role.as_deref().unwrap_or("");

        // Stage 1: enforce RBAC on strictly Planner-only canonical tools before
        // inspecting action arguments so non-planners cannot probe them.
        if is_canonical_planner_tool(tool_name) {
            if session.is_instance() {
                return rpc_error(
                    rpc_id,
                    -32003,
                    "instance credential restricted to Prover tools",
                );
            }
            if !matches!(primary_role, "planner" | "admin") {
                return rpc_error(rpc_id, -32003, "planner role required");
            }
        }

        if is_legacy_alias(tool_name) {
            tracing::debug!(
                target: "proofmesh.mcp",
                legacy_tool = tool_name,
                "deprecated legacy MCP tool alias invoked"
            );
        }

        // Stage 2: resolve canonical orthogonal tools to underlying native handlers.
        let resolved = match orthogonal::resolve(tool_name, &args) {
            Ok(resolved) => resolved,
            Err(err) => return tool_error(rpc_id, err.to_string()),
        };
        let target = resolved.target;

        // Stage 3: strict RBAC boundaries on the resolved underlying native tool.
        if session.is_instance() && !is_prover_tool(target) {
            return rpc_error(
                rpc_id,
                -32003,
                "instance credential restricted to Prover tools",
            );
        }
        if is_admin_tool(target) && primary_role != "admin" {
            return rpc_error(rpc_id, -32003, "admin role required");
        }
        if is_planner_tool(target) && !matches!(primary_role, "planner" | "admin") {
            return rpc_error(rpc_id, -32003, "planner role required");
        }
        if !can_call_tool(primary_role, target) {
            return rpc_error(rpc_id, -32003, "role not permitted to call tool");
        }
        if target == "create_task" && !session.can_create_tasks() {
            return rpc_error(rpc_id, -32003, "planner task creation disabled by host");
        }
        if target == "review_replan_proposal"
            && !session.allow_agent_approve_replan
            && resolved.args.get("decision").and_then(Value::as_str) == Some("approve")
        {
            return rpc_error(
                rpc_id,
                -32003,
                "review_replan_proposal approval requires human approval via Web Console under the current Host approval policy",
            );
        }

        // Pre-execute: activity/action only, never caller-supplied identity (#1093).
        // Substantive candidates delay their single PG touch until the result is
        // known, so a successful call can carry attribution in that same write.
        let substantive_candidate = crate::presence::is_substantive_work_target(target);
        self.note_mcp_activity(session, tool_name, None, now);
        if target != "report_presence" && !substantive_candidate {
            self.touch_mcp_presence(session, tool_name, None, now).await;
        }

        let executed = self
            .execute_native_tool(session, target, &resolved.args, now)
            .await;
        self.note_mcp_tool_success(session, tool_name, target, &resolved.args, &executed, now)
            .await;
        match executed {
            Ok(payload) => tool_ok(rpc_id, &payload),
            Err(NativeToolError::Rpc(code, msg)) => rpc_error(rpc_id, code, msg),
            Err(NativeToolError::Domain(err)) => {
                // Share the exact same error-sanitization boundary as HTTP
                // (`pm-router::error`) so internal/SQL/credential/path details
                // are logged server-side (inside the active `pm_req` span with
                // request_id) and never returned to MCP callers (#807 / #876).
                let projection = pm_domain::project_client_error(&err);
                if projection.redacted_for_client {
                    tracing::error!(
                        target: "proofmesh.mcp",
                        kind = ?projection.kind,
                        error = %pm_domain::redact_checkpoint_text(&err.to_string()),
                        "sanitized MCP tool error"
                    );
                }
                tool_error(rpc_id, projection.client_message)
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
                let (available_minutes, max_verify_attempts) = bounds::claim_budgets(args)?;
                let allowed_tiers = self
                    .config
                    .model_tiers
                    .eligible_minima(&session.auth, model)?;
                let (model_family, harness, harness_version) =
                    bounds::claim_attribution_fields(args)?;
                let req = ClaimNodeRequest {
                    node_id: node_id.to_string(),
                    agent_id,
                    member_key,
                    model_id: model.into(),
                    allowed_tiers,
                    model_family,
                    harness,
                    harness_version,
                    available_minutes,
                    max_verify_attempts,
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
                };
                let lease = self
                    .repo
                    .claim_node(&req, &|receipt| {
                        crate::dispatch::eligible_holes(receipt, &self.config.model_tiers.tiers)
                            .any(|id| id == node_id)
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
                let query = super::planner_tools::claim_query(args)?;
                let model = optional_present_str(args, "model_id")?.unwrap_or("unknown");
                let (available_minutes, max_verify_attempts) = bounds::claim_budgets(args)?;
                let allowed_tiers = self
                    .config
                    .model_tiers
                    .eligible_minima(&session.auth, model)?;
                let (model_family, harness, harness_version) =
                    bounds::claim_attribution_fields(args)?;
                let candidates = match &self.config.planner_tools {
                    Some(preview) => preview.claim_candidates(session, &query, now).await?,
                    None => {
                        return Err(DomainError::ServiceUnavailable(
                            "dispatch preview is required to claim the next node".into(),
                        )
                        .into())
                    }
                };
                let lease = self
                    .repo
                    .claim_next_node(&ClaimNextNodeRequest {
                        task_ids: query.task_ids,
                        exclude_task_ids: query.exclude_task_ids,
                        required_tags: query.required_tags,
                        candidates,
                        agent_id,
                        member_key,
                        model_id: model.into(),
                        allowed_tiers,
                        model_family,
                        harness,
                        harness_version,
                        available_minutes,
                        max_verify_attempts,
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
                    None => {
                        let mode = self
                            .repo
                            .current_schedule_mode(now)
                            .await
                            .unwrap_or_else(|_| "normal".into());
                        if mode == "pause" {
                            json!({
                                "node_id": null,
                                "claimed": false,
                                "dispatched": false,
                                "schedule_mode": "pause",
                                "reason": "dispatch is restricted by schedule mode 'pause'"
                            })
                        } else {
                            json!({
                                "node_id": null,
                                "claimed": false,
                                "dispatched": false,
                                "reason": "No eligible node matched the filters and model tier. Omitting model_id selects tier U."
                            })
                        }
                    }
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
                let after = optional_nonempty_str(args, "after_node_id")?;
                let limit = optional_i64(args, "limit")?;
                if limit.is_some_and(|n| !(1..=200).contains(&n)) {
                    return Err(
                        DomainError::BadRequest("limit must be between 1 and 200".into()).into(),
                    );
                }
                if after.is_some() && limit.is_none() {
                    return Err(
                        DomainError::BadRequest("after_node_id requires limit".into()).into(),
                    );
                }
                // Fetch one extra row to detect another page without counting the whole task.
                let mut items = self
                    .repo
                    .list_open_nodes_page(task_id, now, after, limit.map(|n| n + 1))
                    .await
                    .map_err(DataError::into_domain)?;
                let mut reply = json!({"task_id": task_id});
                if let Some(limit) = limit {
                    let more = items.len() > limit as usize;
                    items.truncate(limit as usize);
                    reply["next_after_node_id"] = if more {
                        json!(items.last().map(|item| &item.node_id))
                    } else {
                        Value::Null
                    };
                }
                let mut nodes: Vec<_> = items.into_iter().map(|item| json!(item)).collect();
                self.annotate_handoffs(session, &mut nodes).await;
                reply["nodes"] = Value::Array(nodes);
                Ok(reply)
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
                let parsed = bounds::parse_checkpoint(args, &agent_id, &self.config.model_tiers)?;
                let release = optional_bool(args, "release")?.unwrap_or(false);
                let lease_epoch = optional_i32(args, "lease_epoch")?;
                let expected_version = optional_i32(args, "version")?;
                let submission_id =
                    optional_present_str(args, "submission_id")?.map(str::to_string);
                validate_paired_submission(lease_epoch, submission_id.as_deref(), false)?;
                let (input_tokens, output_tokens, total_tokens) = validate_token_usage(
                    optional_i64(args, "tokens_used")?,
                    optional_i64(args, "input_tokens")?,
                    optional_i64(args, "output_tokens")?,
                )?;
                let request_digest = submission_id
                    .as_ref()
                    .map(|_| canonical_digest("save_checkpoint", args));
                let outcome = self
                    .repo
                    .save_checkpoint(&SaveCheckpointRequest {
                        node_id: node_id.to_string(),
                        agent_id,
                        member_key,
                        lease_epoch,
                        expected_version,
                        checkpoint_code: parsed.checkpoint_code,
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
                match parsed.warning {
                    Some(bounds::CheckpointWarning::Empty) => {
                        reply["checkpoint_warning"] = json!(EMPTY_CHECKPOINT_WARNING);
                    }
                    Some(bounds::CheckpointWarning::NoteOnly) => {
                        reply["checkpoint_warning"] = json!(NOTE_ONLY_CHECKPOINT_WARNING);
                    }
                    None => {}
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
                let operation = jobs::ProofDeliveryOperation::parse(tool_name)?;
                let command = jobs::decode_proof_delivery_command(operation, args)?;
                self.deliver_proof(session, command, now).await
            }
            "get_verification_job" => {
                let job_id = required_str(args, "job_id")?;
                self.read_verification_job(session, job_id, now).await
            }
            "submit_skeleton" => {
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
                    optional_str(args, "default_difficulty").unwrap_or("chore");
                let keep_fallback = optional_str(args, "keep_fallback").unwrap_or("rollback");
                if !matches!(keep_fallback, "rollback" | "open") {
                    return Err(DomainError::BadRequest(
                        "keep_fallback must be rollback or open".into(),
                    )
                    .into());
                }
                if args.get("keep_child_id").is_some_and(|v| !v.is_null()) {
                    return Err(DomainError::BadRequest(
                        "keep_child_id is only valid for decompose_node(mode=\"refinement\")"
                            .into(),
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
                let commit_req = CommitDecompositionRequest {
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
                    request_digest: Some(request_digest.clone()),
                    now,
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
                    crate::verifier::McpDecompositionOutcome::Committed(outcome) => {
                        Ok(json!(outcome))
                    }
                    crate::verifier::McpDecompositionOutcome::Rejected(payload) => Ok(payload),
                }
            }
            "submit_refinement" => {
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
                let keep_child_id =
                    parse_refinement_keep_child_id(args, &children, &shared_child_ids)?;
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
                let commit_req = CommitDecompositionRequest {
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
                    keep_child_id,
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
                    request_digest: explicit_submission.then(|| request_digest.clone()),
                    now,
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
                    crate::verifier::McpDecompositionOutcome::Committed(outcome) => {
                        Ok(json!(outcome))
                    }
                    crate::verifier::McpDecompositionOutcome::Rejected(payload) => Ok(payload),
                }
            }
            "post_note" => {
                let (task_id, node_id, content) = bounds::post_note_fields(args)?;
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
                        task_id,
                        node_id,
                        author_member,
                        author_role,
                        kind: kind.to_string(),
                        authority: authority.to_string(),
                        content,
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
                let verification_job_access = self
                    .verification_job_access_for_overview(session, &bundle)
                    .await;
                Ok(build_task_overview_payload(
                    &bundle,
                    self.config.import_evidence.as_ref(),
                    &verification_job_access,
                    now,
                ))
            }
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

#[cfg(test)]
mod reflector_tests;
