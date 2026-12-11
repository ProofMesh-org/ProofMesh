//! Phase 3 MCP JSON-RPC 2.0 protocol dispatcher and high-frequency proof control plane
//! (`pm-service::mcp`, strictly zero SQL / zero HTTP).

pub mod catalog;
pub mod skeleton;

use crate::auth::{AuthContext, VERIFIER_ROLES};
use crate::mcp::catalog::{
    is_admin_tool, is_known_tool, is_planner_tool, is_prover_tool, is_scoped_research_tool,
    tools_for_role, ExplorationDiscovery, McpRoutingPolicy, McpToolRoute, DECOMPOSITION_GUIDANCE,
    FAILURE_CLASSES, MCP_PROTOCOL_VERSIONS, NOTE_KINDS,
};
use crate::mcp::skeleton::{check_scoped_fragment, expand_skeleton, validate_module_names};
use pm_data::{DataError, NodeWriteRepository};
use pm_domain::{
    ChildNodeSpec, ClaimNextNodeRequest, ClaimNodeRequest, CommitDecompositionRequest, DomainError,
    EnqueueVerificationJobRequest, ListNotesQuery, PostNoteRequest, PublicVerificationJobRecord,
    RenewLeaseRequest, ReportFailureRequest, ReportPresenceRequest, SaveCheckpointRequest,
    HOST_VERSION,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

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
    pub instance_session: Option<String>,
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
    pub max_active_leases_per_member: Option<i64>,
    pub routing: McpRoutingPolicy,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            default_lease_ttl_seconds: 1800.0,
            initial_activity_ttl_seconds: 600.0,
            max_active_leases_per_member: None,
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

fn escape_json_ascii(compact_json: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(compact_json.len());
    for ch in compact_json.chars() {
        if (ch as u32) < 0x7f {
            out.push(ch);
        } else {
            let mut buf = [0_u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                let _ = write!(&mut out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// Compute a submission payload digest byte-for-byte identical to Python
/// `Submission.from_request` (`json.dumps(payload, sort_keys=True, separators=(",", ":"))`).
pub fn submission_payload_digest(payload: &Value) -> String {
    let encoded = escape_json_ascii(&payload.to_string());
    hex::encode(Sha256::digest(encoded.as_bytes()))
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

const MAX_TOKEN_COUNT: i64 = 1_i64 << 62;

/// Validate reported token usage aligned with `proofmesh/service.py::validate_token_usage`.
pub fn validate_token_usage(
    tokens_used: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
) -> Result<(i64, i64, i64), DomainError> {
    for value in [tokens_used, input_tokens, output_tokens]
        .into_iter()
        .flatten()
    {
        if !(0..=MAX_TOKEN_COUNT).contains(&value) {
            return Err(DomainError::BadRequest(
                "token counts must be integers from 0 to 2**62".into(),
            ));
        }
    }
    let inp = input_tokens.unwrap_or(0);
    let outp = output_tokens.unwrap_or(0);
    let subtotal = inp
        .checked_add(outp)
        .ok_or_else(|| DomainError::BadRequest("token counts overflow".into()))?;
    if let Some(total) = tokens_used {
        if total < subtotal {
            return Err(DomainError::BadRequest(
                "tokens_used must cover input_tokens + output_tokens".into(),
            ));
        }
        return Ok((inp, outp, total));
    }
    Ok((inp, outp, subtotal))
}

fn validate_submission_id_str(submission_id: &str) -> Result<(), DomainError> {
    if submission_id.is_empty()
        || submission_id.len() > 96
        || !submission_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(DomainError::BadRequest(
            "submission_id must be 1-96 ASCII letters, digits, dots, underscores, or hyphens"
                .into(),
        ));
    }
    Ok(())
}

/// Enforce paired `(lease_epoch, submission_id)` validation matching
/// `proofmesh/service.py::lease_submission` and `proofmesh/submissions.py`.
fn validate_paired_submission(
    lease_epoch: Option<i32>,
    submission_id: Option<&str>,
    required: bool,
) -> Result<(), DomainError> {
    if !required && lease_epoch.is_none() && submission_id.is_none() {
        return Ok(());
    }
    let Some(epoch) = lease_epoch else {
        return Err(DomainError::BadRequest(
            "lease_epoch and submission_id must be provided together".into(),
        ));
    };
    let Some(sub_id) = submission_id else {
        return Err(DomainError::BadRequest(
            "lease_epoch and submission_id must be provided together".into(),
        ));
    };
    if epoch < 1 {
        return Err(DomainError::BadRequest(
            "lease_epoch must be the positive integer returned by claim".into(),
        ));
    }
    validate_submission_id_str(sub_id)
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

fn optional_str_list(args: &Value, key: &str) -> Result<Vec<String>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| {
                        DomainError::BadRequest(format!("{key} must contain non-empty strings"))
                    })
            })
            .collect(),
        Some(_) => Err(DomainError::BadRequest(format!(
            "{key} must be an array of strings"
        ))),
    }
}

fn authorize_verification_job(
    session: &McpSession,
    job: &PublicVerificationJobRecord,
) -> Result<(), (i64, String)> {
    let primary_role = session.auth.primary_role.as_deref().unwrap_or("");
    let allowed = if let Some(ref inst) = session.instance_session {
        job.instance_session.as_deref() == Some(inst.as_str())
            && session.auth.member_id == job.authenticated_member
    } else {
        primary_role == "admin"
            || (matches!(primary_role, "planner" | "prover")
                && session.auth.member_id == job.authenticated_member)
    };
    if !allowed {
        return Err((-32003, "verification job belongs to another caller".into()));
    }
    Ok(())
}

fn verification_job_payload(job: &PublicVerificationJobRecord) -> Value {
    let mut parsed_result = job
        .result_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    if let Some(Value::Object(ref mut map)) = parsed_result {
        if !job.explicit_submission {
            map.remove("submission_id");
        }
        if let Some(ok) = map.get("ok").and_then(Value::as_bool) {
            let error_code = if ok {
                Value::Null
            } else {
                let code = match map.get("execution_class").and_then(Value::as_str) {
                    Some("ENV_FAULT") => "WORKER_ENV_FAULT",
                    Some("RESOURCE_LIMIT") => "RESOURCE_LIMIT",
                    Some("TRANSPORT") => "TRANSPORT_TIMEOUT",
                    _ => "COMPILE_ERROR",
                };
                Value::String(code.into())
            };
            let retryable = match map.get("retryable") {
                Some(Value::Bool(b)) => *b,
                Some(Value::Number(n)) => {
                    n.as_i64().is_some_and(|i| i != 0)
                        || n.as_u64().is_some_and(|u| u != 0)
                        || n.as_f64().is_some_and(|f| f != 0.0)
                }
                _ => false,
            };
            let peak_rss = map
                .get("peak_rss_mb")
                .and_then(Value::as_f64)
                .and_then(serde_json::Number::from_f64)
                .map(Value::Number)
                .unwrap_or(Value::Null);
            let resource_limits = map
                .get("resource_limits")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            map.insert("error_code".into(), error_code);
            map.insert("retryable".into(), Value::Bool(retryable));
            map.insert("peak_rss_mb".into(), peak_rss);
            map.insert("resource_limits".into(), resource_limits);
        }
    }
    json!({
        "job_id": job.job_id,
        "status": job.status,
        "pending": job.pending,
        "operation": job.operation,
        "node_id": job.node_id,
        "node_version": job.node_version,
        "lease_epoch": job.lease_epoch,
        "submission_id": job.submission_id,
        "result": parsed_result,
    })
}

fn parse_child_specs(args: &Value) -> Result<Vec<ChildNodeSpec>, DomainError> {
    let Some(items) = args.get("child_specs").and_then(Value::as_array) else {
        return Err(DomainError::BadRequest(
            "child_specs must be an array".into(),
        ));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(DomainError::BadRequest(
                "each child_spec must be an object".into(),
            ));
        };
        let node_id = obj
            .get("node_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| DomainError::BadRequest("child_spec.node_id is required".into()))?;
        let statement = obj
            .get("statement")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| DomainError::BadRequest("child_spec.statement is required".into()))?;
        let difficulty = obj
            .get("difficulty")
            .and_then(Value::as_str)
            .unwrap_or("normal");
        if !matches!(difficulty, "hard" | "normal" | "chore") {
            return Err(DomainError::BadRequest(
                "child_spec.difficulty must be hard, normal, or chore".into(),
            ));
        }
        let min_tier = match obj.get("min_tier") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if matches!(s.as_str(), "S" | "A" | "B" | "C") => {
                Some(s.clone())
            }
            Some(_) => {
                return Err(DomainError::BadRequest(
                    "child_spec.min_tier must be S, A, B, or C".into(),
                ))
            }
        };
        let preferred_tier = match obj.get("preferred_tier") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if matches!(s.as_str(), "S" | "A" | "B" | "C") => {
                Some(s.clone())
            }
            Some(_) => {
                return Err(DomainError::BadRequest(
                    "child_spec.preferred_tier must be S, A, B, or C".into(),
                ))
            }
        };
        let item_val = Value::Object(obj.clone());
        let imports = validate_module_names(&optional_str_list(&item_val, "imports")?)?;
        out.push(ChildNodeSpec {
            node_id: node_id.to_string(),
            hole_name: None,
            statement: statement.to_string(),
            imports,
            depends_on: optional_str_list(&item_val, "depends_on")?,
            difficulty: difficulty.to_string(),
            min_tier,
            preferred_tier,
            hypothesis_changes: optional_str_list(&item_val, "hypothesis_changes")?,
            planner_guidance: obj
                .get("planner_guidance")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        });
    }
    Ok(out)
}

impl<R: NodeWriteRepository> McpService<R> {
    /// Enqueue a verification job through the HTTP REST endpoint
    /// (`POST /api/verification-jobs`), sharing exact validation and authorization
    /// with the MCP `verify_draft` / `submit_proof` tools.
    pub async fn enqueue_verification_job_http(
        &self,
        session: &McpSession,
        args: &Value,
        now: f64,
    ) -> Result<Value, DomainError> {
        if session.is_verifier_role() {
            return Err(DomainError::Forbidden(
                "verifier role restricted to worker endpoints".into(),
            ));
        }
        let Some(obj) = args.as_object() else {
            return Err(DomainError::BadRequest(
                "invalid verification job arguments".into(),
            ));
        };
        const ALLOWED_KEYS: &[&str] = &[
            "operation",
            "node_id",
            "agent_id",
            "proof_body",
            "helpers",
            "lease_epoch",
            "submission_id",
            "tokens_used",
            "input_tokens",
            "output_tokens",
            "imports",
        ];
        if obj.keys().any(|k| !ALLOWED_KEYS.contains(&k.as_str())) {
            return Err(DomainError::BadRequest(
                "invalid verification job arguments".into(),
            ));
        }
        let operation = obj
            .get("operation")
            .and_then(Value::as_str)
            .filter(|op| matches!(*op, "verify_draft" | "submit_proof"))
            .ok_or_else(|| {
                DomainError::BadRequest("operation must be verify_draft or submit_proof".into())
            })?;
        self.execute_verification_enqueue(session, operation, args, now)
            .await
            .map_err(native_error_to_domain)
    }

    /// Fetch a verification job through the HTTP REST endpoint
    /// (`GET /api/verification-jobs/{job_id}`).
    pub async fn get_verification_job_http(
        &self,
        session: &McpSession,
        job_id: &str,
        now: f64,
    ) -> Result<Value, DomainError> {
        if session.is_verifier_role() {
            return Err(DomainError::Forbidden(
                "verifier role restricted to worker endpoints".into(),
            ));
        }
        let job = self
            .repo
            .get_verification_job(job_id, now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound("verification job not found".into()))?;
        authorize_verification_job(session, &job)
            .map_err(|(_, msg)| DomainError::Forbidden(msg))?;
        Ok(verification_job_payload(&job))
    }

    async fn execute_verification_enqueue(
        &self,
        session: &McpSession,
        operation: &str,
        args: &Value,
        now: f64,
    ) -> Result<Value, NativeToolError> {
        let node_id = required_str(args, "node_id")?;
        let proof_body = required_str(args, "proof_body")?;
        let helpers = optional_str(args, "helpers").unwrap_or("");
        check_scoped_fragment(proof_body, "proof_body", false)?;
        check_scoped_fragment(helpers, "helpers", true)?;
        let imports_supplied = args.get("imports").is_some_and(|v| !v.is_null());
        let imports = validate_module_names(&optional_str_list(args, "imports")?)?;
        let agent_id = resolve_agent_id(session, args)?;
        let member_id = session
            .auth
            .member_id
            .clone()
            .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
        let lease_epoch = optional_i32(args, "lease_epoch")?;
        let submission_id = optional_str(args, "submission_id").map(str::to_string);
        validate_paired_submission(lease_epoch, submission_id.as_deref(), false)?;
        let explicit_submission = lease_epoch.is_some();

        let input_tokens = optional_i64(args, "input_tokens")?;
        let output_tokens = optional_i64(args, "output_tokens")?;
        let tokens_used = optional_i64(args, "tokens_used")?;
        if operation == "verify_draft"
            && (input_tokens.is_some() || output_tokens.is_some() || tokens_used.is_some())
        {
            return Err(DomainError::BadRequest("token counts require submit_proof".into()).into());
        }

        let mut payload = json!({
            "proof_body": proof_body,
            "helpers": helpers,
        });
        if imports_supplied {
            payload["imports"] = json!(imports);
        }
        if operation == "submit_proof" {
            let (inp, outp, tot) = validate_token_usage(tokens_used, input_tokens, output_tokens)?;
            payload["tokens"] = json!([inp, outp, tot]);
        }

        let request_digest = submission_payload_digest(&payload);
        let job = self
            .repo
            .enqueue_verification_job(&EnqueueVerificationJobRequest {
                operation: operation.to_string(),
                node_id: node_id.to_string(),
                agent_id,
                member_id,
                authenticated_member: session.auth.member_id.clone(),
                instance_session: session.instance_session.clone(),
                caller_role: session.auth.primary_role.clone(),
                lease_epoch,
                submission_id,
                explicit_submission,
                request_digest,
                request_json: payload.to_string(),
                lease_ttl_seconds: self.config.default_lease_ttl_seconds,
                now,
            })
            .await
            .map_err(DataError::into_domain)?;
        authorize_verification_job(session, &job)?;
        Ok(verification_job_payload(&job))
    }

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
                let lease = self
                    .repo
                    .claim_next_node(&ClaimNextNodeRequest {
                        task_ids,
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
                    Some(lease) => {
                        let mut reply = json!(lease);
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
                let submission_id = optional_str(args, "submission_id").map(str::to_string);
                validate_paired_submission(lease_epoch, submission_id.as_deref(), false)?;
                let (input_tokens, output_tokens, _) = validate_token_usage(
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
                let _ = validate_token_usage(
                    optional_i64(args, "tokens_used")?,
                    optional_i64(args, "input_tokens")?,
                    optional_i64(args, "output_tokens")?,
                )?;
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

                let (input_tokens, output_tokens, _) = validate_token_usage(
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
                        max_active_leases_per_member: self.config.max_active_leases_per_member,
                        lease_ttl_seconds: self.config.default_lease_ttl_seconds,
                        initial_activity_ttl_seconds: self.config.initial_activity_ttl_seconds,
                        input_tokens,
                        output_tokens,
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
                let (input_tokens, output_tokens, _) = validate_token_usage(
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
                        max_active_leases_per_member: self.config.max_active_leases_per_member,
                        lease_ttl_seconds: self.config.default_lease_ttl_seconds,
                        initial_activity_ttl_seconds: self.config.initial_activity_ttl_seconds,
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

fn native_error_to_domain(err: NativeToolError) -> DomainError {
    match err {
        NativeToolError::Domain(d) => d,
        NativeToolError::Rpc(-32003, msg) => DomainError::Forbidden(msg),
        NativeToolError::Rpc(_, msg) => DomainError::BadRequest(msg),
    }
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
