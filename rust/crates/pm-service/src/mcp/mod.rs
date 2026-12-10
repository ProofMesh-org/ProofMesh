//! Phase 3 MCP JSON-RPC 2.0 protocol dispatcher and high-frequency proof control plane
//! (`pm-service::mcp`, strictly zero SQL / zero HTTP).

pub mod catalog;

use crate::auth::{AuthContext, VERIFIER_ROLES};
use crate::mcp::catalog::{
    is_admin_tool, is_known_tool, is_planner_tool, is_prover_tool, is_scoped_research_tool,
    tools_for_role, ExplorationDiscovery, McpRoutingPolicy, McpToolRoute, DECOMPOSITION_GUIDANCE,
    FAILURE_CLASSES, MCP_PROTOCOL_VERSIONS, NOTE_KINDS,
};
use pm_data::{DataError, NodeWriteRepository};
use pm_domain::{
    ClaimNextNodeRequest, ClaimNodeRequest, DomainError, ListNotesQuery, PostNoteRequest,
    RenewLeaseRequest, ReportFailureRequest, ReportPresenceRequest, SaveCheckpointRequest,
    HOST_VERSION,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Authenticated MCP session context derived from `AuthContext` + optional delegation scope.
#[derive(Debug, Clone, Default)]
pub struct McpSession {
    pub auth: AuthContext,
    pub research_work_id: Option<i64>,
    pub research_epoch: Option<i64>,
    pub handoff_only: bool,
    pub exploration: ExplorationDiscovery,
    pub allow_agent_approve_replan: bool,
    pub allow_planner_adopt: bool,
    pub planner_can_create_tasks: bool,
}

impl McpSession {
    pub fn from_auth(auth: AuthContext) -> Self {
        Self {
            auth,
            planner_can_create_tasks: true,
            ..Default::default()
        }
    }

    pub fn discovery_role(&self) -> &str {
        if self.handoff_only {
            "research_handoff"
        } else if self.research_work_id.is_some() {
            "research_session"
        } else {
            self.auth.primary_role.as_deref().unwrap_or("prover")
        }
    }

    pub fn is_verifier_role(&self) -> bool {
        self.auth.verifier_only()
            || self
                .auth
                .primary_role
                .as_deref()
                .is_some_and(|r| VERIFIER_ROLES.contains(&r))
    }

    pub fn is_instance(&self) -> bool {
        self.auth.instance_enabled.is_some()
    }
}

/// Dispatch result returned by `McpService::dispatch` to the transport adapter (`pm-router`).
#[derive(Debug, Clone, PartialEq)]
pub enum McpOutcome {
    /// Complete JSON-RPC 2.0 response payload.
    Reply(Value),
    /// JSON-RPC 2.0 notification (no `id` field); transport returns empty 204/200.
    NotificationAccepted,
    /// Per-tool fallback signal: proxy the original `POST /mcp` request to Python Host.
    FallbackPython { tool_name: String },
}

/// Configuration knobs for Phase 3 MCP proof state machine.
#[derive(Debug, Clone)]
pub struct McpConfig {
    pub default_lease_ttl_seconds: f64,
    pub initial_activity_ttl_seconds: f64,
    pub routing: McpRoutingPolicy,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            default_lease_ttl_seconds: 1800.0,
            initial_activity_ttl_seconds: 600.0,
            routing: McpRoutingPolicy::default(),
        }
    }
}

/// Stateless MCP JSON-RPC 2.0 dispatcher backed by `NodeWriteRepository`.
#[derive(Debug, Clone)]
pub struct McpService<R> {
    repo: R,
    config: McpConfig,
}

impl<R> McpService<R> {
    pub fn new(repo: R, config: McpConfig) -> Self {
        Self { repo, config }
    }

    pub fn routing(&self) -> &McpRoutingPolicy {
        &self.config.routing
    }
}

fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> McpOutcome {
    McpOutcome::Reply(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    }))
}

fn rpc_ok(id: Value, result: Value) -> McpOutcome {
    McpOutcome::Reply(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    }))
}

fn tool_ok(id: Value, payload: &Value) -> McpOutcome {
    let is_error = payload
        .as_object()
        .and_then(|o| o.get("ok"))
        .and_then(Value::as_bool)
        == Some(false);
    rpc_ok(
        id,
        json!({
            "content": [{"type": "text", "text": payload.to_string()}],
            "isError": is_error,
        }),
    )
}

fn tool_error(id: Value, message: impl Into<String>) -> McpOutcome {
    rpc_ok(
        id,
        json!({
            "content": [{"type": "text", "text": message.into()}],
            "isError": true,
        }),
    )
}

fn valid_rpc_id(value: &Value) -> bool {
    match value {
        Value::String(_) => true,
        Value::Number(n) => n.is_i64() || n.is_u64(),
        _ => false,
    }
}

fn canonical_digest(operation: &str, args: &Value) -> String {
    let payload = json!({"op": operation, "args": args}).to_string();
    hex::encode(Sha256::digest(payload.as_bytes()))
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, DomainError> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| DomainError::BadRequest(format!("{key} must be a non-empty string")))
}

fn optional_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn optional_i32(args: &Value, key: &str) -> Result<Option<i32>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| DomainError::BadRequest(format!("{key} must be an integer"))),
    }
}

fn optional_i64(args: &Value, key: &str) -> Result<Option<i64>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| DomainError::BadRequest(format!("{key} must be an integer"))),
    }
}

fn resolve_agent_id(session: &McpSession, args: &Value) -> Result<String, (i64, String)> {
    if let Some(ref inst_agent) = session.auth.agent_id {
        if let Some(supplied) = args.get("agent_id") {
            let Some(supplied_str) = supplied.as_str() else {
                return Err((-32602, "agent_id must be a string".into()));
            };
            if supplied_str != inst_agent {
                return Err((
                    -32003,
                    "agent_id does not match this Prover instance".into(),
                ));
            }
        }
        return Ok(inst_agent.clone());
    }

    let agent = match args.get("agent_id") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.as_str(),
        Some(_) => return Err((-32602, "agent_id must be a string".into())),
        None => match session.auth.member_id.as_deref() {
            Some(m) => m,
            None => return Err((-32602, "agent_id is required".into())),
        },
    };
    if let Some(ref member_id) = session.auth.member_id {
        let prefix = format!("{member_id}:");
        if agent != member_id && !agent.starts_with(&prefix) {
            return Err((
                -32003,
                "agent_id does not belong to authenticated member".into(),
            ));
        }
    }
    Ok(agent.to_string())
}

fn canonical_member_from_agent(agent: &str) -> String {
    agent.split(':').next().unwrap_or(agent).trim().to_string()
}

impl<R: NodeWriteRepository> McpService<R> {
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
        let can_create = role != "planner"
            || session.auth.member_id.is_none()
            || session.planner_can_create_tasks;
        let names = tools_for_role(
            role,
            session.allow_agent_approve_replan,
            exploration,
            can_create,
        );
        let tools: Vec<Value> = names
            .into_iter()
            .map(|name| {
                json!({
                    "name": name,
                    "inputSchema": {"type": "object"},
                })
            })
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
        if tool_name == "review_replan_proposal" && !session.allow_agent_approve_replan {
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
        if host_checkpoint || self.config.routing.route(tool_name) == McpToolRoute::FallbackPython {
            return McpOutcome::FallbackPython {
                tool_name: tool_name.to_string(),
            };
        }

        match self
            .execute_native_tool(session, tool_name, &args, now)
            .await
        {
            Ok(payload) => tool_ok(rpc_id, &payload),
            Err(NativeToolError::Rpc(code, msg)) => rpc_error(rpc_id, code, msg),
            Err(NativeToolError::Domain(err)) => tool_error(rpc_id, err.to_string()),
        }
    }

    async fn execute_native_tool(
        &self,
        session: &McpSession,
        tool_name: &str,
        args: &Value,
        now: f64,
    ) -> Result<Value, NativeToolError> {
        match tool_name {
            "claim_node" => {
                let node_id = required_str(args, "node_id")?;
                let agent_id = resolve_agent_id(session, args)?;
                let member_key = session
                    .auth
                    .member_id
                    .clone()
                    .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
                let lease = self
                    .repo
                    .claim_node(&ClaimNodeRequest {
                        node_id: node_id.to_string(),
                        agent_id,
                        member_key,
                        model_id: optional_str(args, "model_id").unwrap_or("unknown").into(),
                        model_family: optional_str(args, "model_family")
                            .unwrap_or("unknown")
                            .into(),
                        harness: optional_str(args, "harness").unwrap_or("unknown").into(),
                        harness_version: optional_str(args, "harness_version")
                            .unwrap_or("unknown")
                            .into(),
                        lease_ttl_seconds: self.config.default_lease_ttl_seconds,
                        initial_activity_ttl_seconds: self.config.initial_activity_ttl_seconds,
                        now,
                    })
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(json!(lease))
            }
            "claim_next_node" => {
                let agent_id = resolve_agent_id(session, args)?;
                let member_key = session
                    .auth
                    .member_id
                    .clone()
                    .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
                let task_id = optional_str(args, "task_id").map(str::to_string);
                let lease = self
                    .repo
                    .claim_next_node(&ClaimNextNodeRequest {
                        task_id,
                        agent_id,
                        member_key,
                        model_id: optional_str(args, "model_id").unwrap_or("unknown").into(),
                        model_family: optional_str(args, "model_family")
                            .unwrap_or("unknown")
                            .into(),
                        harness: optional_str(args, "harness").unwrap_or("unknown").into(),
                        harness_version: optional_str(args, "harness_version")
                            .unwrap_or("unknown")
                            .into(),
                        allowed_tiers: Vec::new(),
                        lease_ttl_seconds: self.config.default_lease_ttl_seconds,
                        initial_activity_ttl_seconds: self.config.initial_activity_ttl_seconds,
                        now,
                    })
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(match lease {
                    Some(item) => json!(item),
                    None => json!({"node_id": null, "claimed": false}),
                })
            }
            "renew_lease" => {
                let node_id = required_str(args, "node_id")?;
                let agent_id = resolve_agent_id(session, args)?;
                let lease_epoch = optional_i32(args, "lease_epoch")?;
                let status = self
                    .repo
                    .renew_lease(&RenewLeaseRequest {
                        node_id: node_id.to_string(),
                        agent_id,
                        lease_epoch,
                        lease_ttl_seconds: self.config.default_lease_ttl_seconds,
                        now,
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
                Ok(json!({"task_id": task_id, "nodes": items}))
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
                let release = args
                    .get("release")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let lease_epoch = optional_i32(args, "lease_epoch")?;
                let expected_version = optional_i32(args, "version")?;
                let input_tokens = optional_i64(args, "input_tokens")?.unwrap_or(0);
                let output_tokens = optional_i64(args, "output_tokens")?.unwrap_or(0);
                let submission_id = optional_str(args, "submission_id").map(str::to_string);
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
                        checkpoint_code,
                        release,
                        input_tokens,
                        output_tokens,
                        submission_id,
                        request_digest,
                        now,
                    })
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(json!(outcome))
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
                let request_digest = submission_id
                    .as_ref()
                    .map(|_| canonical_digest("report_failure", args));
                let outcome = self
                    .repo
                    .report_failure(&ReportFailureRequest {
                        node_id: node_id.to_string(),
                        agent_id,
                        member_key,
                        model_family: optional_str(args, "model_family")
                            .unwrap_or("unknown")
                            .into(),
                        lease_epoch,
                        expected_version,
                        failure_class: failure_class.to_string(),
                        strategy_fingerprint: optional_str(args, "strategy_fingerprint")
                            .unwrap_or("")
                            .into(),
                        tried_approach: optional_str(args, "tried_approach").unwrap_or("").into(),
                        lean_error_digest: optional_str(args, "lean_error_digest")
                            .unwrap_or("")
                            .into(),
                        verifiable_fact: optional_str(args, "verifiable_fact").unwrap_or("").into(),
                        recommended_action: optional_str(args, "recommended_action")
                            .unwrap_or("")
                            .into(),
                        compiler_fact: optional_str(args, "compiler_fact").unwrap_or("").into(),
                        compiler_digest: optional_str(args, "compiler_digest").unwrap_or("").into(),
                        release,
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
                let model_id = required_str(args, "model_id")?;
                let harness = required_str(args, "harness")?;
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
                        harness: harness.to_string(),
                        model_id: model_id.to_string(),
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
            _ => Err(NativeToolError::Domain(DomainError::Internal(format!(
                "tool {tool_name} is not wired natively"
            )))),
        }
    }
}

enum NativeToolError {
    Rpc(i64, String),
    Domain(DomainError),
}

impl From<DomainError> for NativeToolError {
    fn from(value: DomainError) -> Self {
        Self::Domain(value)
    }
}

impl From<(i64, String)> for NativeToolError {
    fn from((code, msg): (i64, String)) -> Self {
        Self::Rpc(code, msg)
    }
}
