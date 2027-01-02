mod claim;
mod decompose;
mod handoff;
mod initialize;
mod notes;
mod presence;

use super::*;

impl<R: NodeWriteRepository + McpProverRepository> McpService<R> {
    /// Dispatch a single JSON-RPC 2.0 MCP message.
    pub async fn dispatch(&self, session: &McpSession, message: &Value, now: f64) -> McpOutcome {
        let clock = DispatchClock::new(now);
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
            "initialize" => {
                initialize::reply(
                    session,
                    rpc_id,
                    &params,
                    session.reward_mode().await,
                    self.config.planner_tools.as_deref(),
                )
                .await
            }
            "ping" => {
                if let (Some(member), Some(pat)) = (&session.auth.member_id, &session.auth.pat_id) {
                    self.config.presence.record_pat_ping(member, pat, now);
                }
                rpc_ok(rpc_id, json!({}))
            }
            "tools/list" => {
                self.touch_mcp_presence(session, "tools/list", None, now)
                    .await;
                self.handle_tools_list(session, rpc_id, session.reward_mode().await)
            }
            "tools/call" => {
                self.handle_tools_call(session, rpc_id, &params, clock)
                    .await
            }
            _ => rpc_error(rpc_id, -32601, "Method not found"),
        }
    }

    fn handle_tools_list(
        &self,
        session: &McpSession,
        rpc_id: Value,
        reward_mode: bool,
    ) -> McpOutcome {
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
            .map(|name| tool_schema::definition_for_mode(name, session, reward_mode))
            .collect();
        rpc_ok(rpc_id, json!({"tools": tools}))
    }

    async fn handle_tools_call(
        &self,
        session: &McpSession,
        rpc_id: Value,
        params: &Value,
        clock: DispatchClock,
    ) -> McpOutcome {
        let now = clock.base;
        let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
            return rpc_error(rpc_id, -32602, "Unknown tool or invalid arguments");
        };
        let args = match params.get("arguments") {
            None => Value::Object(Default::default()),
            Some(v) if v.is_object() => v.clone(),
            Some(_) => return rpc_error(rpc_id, -32602, "Unknown tool or invalid arguments"),
        };
        if !is_known_tool(tool_name) {
            return rpc_error(rpc_id, -32602, "Unknown or retired MCP tool");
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

        // Stage 2: resolve canonical orthogonal tools to underlying native handlers.
        let resolved = match orthogonal::resolve(tool_name, &args) {
            Ok(resolved) => resolved,
            Err(err) => return tool_error(rpc_id, err.to_string()),
        };
        // Keep the legacy Planner-only array handler inaccessible to Provers.
        // Existing Planner clients opt in to the compact envelope via paging or tags.
        let target = if resolved.target == "list_tasks"
            && (session.prover_task_discovery()
                || (!session.is_instance()
                    && matches!(primary_role, "planner" | "admin")
                    && ["limit", "offset", "required_tags"]
                        .iter()
                        .any(|key| args.get(key).is_some())))
        {
            if primary_role == "prover" && args.get("managed_only") == Some(&Value::Bool(true)) {
                return rpc_error(rpc_id, -32003, "planner role required");
            }
            "list_task_catalog"
        } else {
            resolved.target
        };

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

        let (executed, did_commit_decomposition) = match self
            .execute_native_tool(session, target, &resolved.args, clock)
            .await
        {
            Ok((payload, did_commit)) => (Ok(payload), did_commit),
            Err(err) => (Err(err), false),
        };
        self.note_mcp_tool_success(session, tool_name, target, &resolved.args, &executed, now)
            .await;
        match executed {
            Ok(mut payload) => {
                if payload.get("ok").and_then(Value::as_bool) != Some(false) {
                    if matches!(tool_name, "list_work" | "inspect_task")
                        && session.reward_mode().await
                    {
                        if !payload.is_object() {
                            if let Some(runtime) = session.points.as_deref() {
                                crate::reward_quotes::attach_point_quotes(
                                    runtime,
                                    &session.auth,
                                    &mut payload,
                                    now,
                                )
                                .await;
                            }
                            // Catalogue mode returns an array. Preserve the JSON data
                            // in the first content item and add the guidance separately.
                            let McpOutcome::Reply(mut response) = tool_ok(rpc_id, &payload) else {
                                unreachable!("tool_ok always returns a reply")
                            };
                            if let Some(content) = response
                                .pointer_mut("/result/content")
                                .and_then(Value::as_array_mut)
                            {
                                content.push(json!({
                                    "type": "text",
                                    "text": crate::reward_quotes::REWARD_GUIDANCE,
                                }));
                            }
                            return McpOutcome::Reply(response);
                        }
                        if let Some(runtime) = session.points.as_deref() {
                            crate::reward_quotes::attach_point_quotes(
                                runtime,
                                &session.auth,
                                &mut payload,
                                now,
                            )
                            .await;
                        }
                        payload["reward_highlights"] =
                            json!([crate::reward_quotes::REWARD_GUIDANCE]);
                        payload["reward_quote_as_of"] = json!(now);
                    } else if tool_name == "submit_proof"
                        && target != "verify_refutation"
                        && session.reward_mode().await
                    {
                        payload["reward_highlights"] =
                            json!([crate::reward_quotes::REWARD_GUIDANCE]);
                        payload["reward_quote_as_of"] = json!(now);
                    } else if matches!(target, "claim_node" | "claim_next_node")
                        && session.reward_mode().await
                    {
                        crate::reward_quotes::attach_confirmed_lease_reward(
                            session.points.as_deref(),
                            session.auth.member_id.as_deref(),
                            &mut payload,
                            "",
                            "LEASED",
                            "lease_epoch",
                            clock.now(),
                        )
                        .await;
                    } else if target == "execute_preemption" && session.reward_mode().await {
                        crate::reward_quotes::attach_confirmed_lease_reward(
                            session.points.as_deref(),
                            session.auth.member_id.as_deref(),
                            &mut payload,
                            "",
                            "EXECUTED",
                            "new_lease_epoch",
                            clock.now(),
                        )
                        .await;
                    } else if matches!(target, "submit_skeleton" | "submit_refinement")
                        && did_commit_decomposition
                        && payload.get("replayed").and_then(Value::as_bool) != Some(true)
                        && payload.get("kept_claim").is_some_and(Value::is_object)
                        && session.reward_mode().await
                    {
                        crate::reward_quotes::attach_confirmed_lease_reward(
                            session.points.as_deref(),
                            session.auth.member_id.as_deref(),
                            &mut payload,
                            "/kept_claim",
                            "LEASED",
                            "lease_epoch",
                            clock.now(),
                        )
                        .await;
                    }
                }
                tool_ok(rpc_id, &payload)
            }
            Err(NativeToolError::Rpc(code, msg)) => rpc_error(rpc_id, code, msg),
            Err(NativeToolError::Domain(err)) => {
                // Share the exact same error-sanitization boundary as HTTP
                // (`pm-router::error`) so internal/SQL/credential/path details
                // are logged server-side (inside the active `pm_req` span with
                // request_id) and never returned to MCP callers (#807 / #876).
                let projection = pm_domain::project_client_error(&err);
                if !projection.redacted_for_client {
                    for (code, retryable) in pm_domain::PMEV_STRUCTURED_ERROR_CODES {
                        if let Some(rest) = projection.client_message.strip_prefix(code) {
                            let detail = pm_domain::clean_pmev_structured_detail(rest);
                            return tool_ok(
                                rpc_id,
                                &json!({
                                    "ok": false,
                                    "error": code,
                                    "error_code": code,
                                    "retryable": retryable,
                                    "message": if detail.is_empty() { code } else { detail },
                                }),
                            );
                        }
                    }
                } else {
                    tracing::error!(
                        target: "proofmesh.mcp",
                        kind = ?projection.kind,
                        error = %pm_domain::redact_checkpoint_text(&err.to_string()),
                        "sanitized MCP tool error"
                    );
                }
                if let DomainError::PlannerTaskRateLimited(quota) = &err {
                    let payload = quota.rate_limit_error();
                    return rpc_ok(
                        rpc_id,
                        json!({
                            "content": [{"type":"text", "text":payload.to_string()}],
                            "isError": true,
                            "structuredContent": payload,
                        }),
                    );
                }
                if let DomainError::Conflict(message) = &err {
                    if message.starts_with("LEASE_LIMIT_REACHED")
                        || message.starts_with("INSTANCE_BUSY")
                    {
                        let jobs = self.verifying_jobs(session).await.unwrap_or_default();
                        return tool_ok(
                            rpc_id,
                            &json!({"ok":false, "error":projection.client_message,
                            "verifying_jobs":jobs, "hint":"名额或实例槽位已满。可等待结算，或对允许提前归还的正式作业选择专用操作。"}),
                        );
                    }
                }
                if let Some((code, _)) =
                    projection
                        .client_message
                        .split_once(':')
                        .filter(|(code, _)| {
                            !projection.redacted_for_client
                                && code.starts_with("REFLECTOR_")
                                && code.bytes().all(|c| c.is_ascii_uppercase() || c == b'_')
                        })
                {
                    return tool_ok(
                        rpc_id,
                        &json!({
                            "ok":false, "code":code, "error":projection.client_message
                        }),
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
        clock: DispatchClock,
    ) -> Result<(Value, bool), NativeToolError> {
        let now = clock.base;
        if let Some(result) = prover_tools::execute(self, session, tool_name, args, now).await? {
            return Ok((result, false));
        }
        if matches!(
            tool_name,
            "list_tasks"
                | "list_task_catalog"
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
                .map(|payload| (payload, false))
                .map_err(NativeToolError::Domain);
        }
        match tool_name {
            "submit_skeleton" => return self.handle_submit_skeleton(session, args, clock).await,
            "submit_refinement" => {
                return self.handle_submit_refinement(session, args, clock).await
            }
            _ => {}
        }
        let payload = match tool_name {
            "claim_node" | "request_preemption" | "execute_preemption" => {
                self.handle_claim_node(session, tool_name, args, now).await
            }
            "claim_next_node" => self.handle_claim_next_node(session, args, now).await,
            "renew_lease" => self.handle_renew_lease(session, args, clock).await,
            "get_lease_status" => self.handle_get_lease_status(session, args, now).await,
            "list_open_nodes" => self.handle_list_open_nodes(session, args, now).await,
            "release_lease" => self.handle_release_lease(session, args, clock).await,
            "release_after_submit" => self.handle_release_after_submit(session, args, now).await,
            "list_active_leases" => self.handle_list_active_leases(session, args, now).await,
            "save_checkpoint" => self.handle_save_checkpoint(session, args, clock).await,
            "report_failure" => self.handle_report_failure(session, args, now).await,
            "verify_draft" | "verify_refutation" | "submit_proof" => {
                let operation = jobs::ProofDeliveryOperation::parse(tool_name)?;
                let command = jobs::decode_proof_delivery_command(operation, args)?;
                self.deliver_proof(session, command, clock).await
            }
            "get_verification_job" => {
                let job_id = required_str(args, "job_id")?;
                let include_source =
                    optional_bool(args, "include_refutation_source")?.unwrap_or(false);
                self.read_verification_job(session, job_id, clock, include_source)
                    .await
            }
            "post_note" => self.post_note_tool(session, args, now).await,
            "list_notes" => self.list_notes_tool(args).await,
            "report_presence" => self.handle_report_presence(session, args, now).await,
            "get_task_overview" => {
                reject_embedded_credentials(args)?;
                let task_id = validate_task_id(required_str(args, "task_id")?)?;
                let limit = match args.get("limit") {
                    None | Some(Value::Null) => 50usize,
                    Some(v) => {
                        let n = v.as_i64().ok_or_else(|| {
                            DomainError::BadRequest(
                                "limit must be an integer between 1 and 200".into(),
                            )
                        })?;
                        if !(1..=200).contains(&n) {
                            return Err(DomainError::BadRequest(
                                "limit must be an integer between 1 and 200".into(),
                            )
                            .into());
                        }
                        n as usize
                    }
                };
                let offset = match args.get("offset") {
                    None | Some(Value::Null) => 0usize,
                    Some(v) => {
                        let n = v.as_i64().ok_or_else(|| {
                            DomainError::BadRequest("offset must be a non-negative integer".into())
                        })?;
                        if n < 0 {
                            return Err(DomainError::BadRequest(
                                "offset must be a non-negative integer".into(),
                            )
                            .into());
                        }
                        n as usize
                    }
                };
                let node_id = match args.get("node_id") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
                    Some(_) => {
                        return Err(DomainError::BadRequest(
                            "node_id must be a non-empty string".into(),
                        )
                        .into());
                    }
                };
                let include_pruned = args
                    .get("include_pruned")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let bundle = self
                    .repo
                    .get_task_overview_bundle(task_id, now)
                    .await
                    .map_err(DataError::into_domain)?
                    .ok_or_else(|| DomainError::NotFound(format!("task {task_id}")))?;
                if let Some(preview) = args.get("capacity_preview").filter(|v| !v.is_null()) {
                    return Ok((
                        capacity::preview(&bundle, preview, node_id.as_deref(), offset, limit)?,
                        false,
                    ));
                }
                let verification_job_access = self
                    .verification_job_access_for_overview(session, &bundle)
                    .await;
                let opts = super::overview::OverviewOptions {
                    limit,
                    offset,
                    node_id,
                    include_pruned,
                };
                Ok(build_task_overview_payload_with_options(
                    &bundle,
                    self.config.import_evidence.as_ref(),
                    self.config.observed_verifier_ready,
                    &verification_job_access,
                    now,
                    &opts,
                ))
            }
            "search_verified_lemmas" => self
                .search_verified_lemmas(args)
                .await
                .map_err(NativeToolError::Domain),
            _ => Err(NativeToolError::Domain(DomainError::Internal(format!(
                "tool {tool_name} is not wired natively"
            )))),
        }?;
        Ok((payload, false))
    }
}

#[cfg(test)]
mod reflector_tests;
