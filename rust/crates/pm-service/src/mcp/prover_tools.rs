//! Native Prover read paths, broadcasts, and replan proposals.
//!
//! This module deliberately contains the MCP-shaped validation and response
//! assembly.  SQL and transaction boundaries stay in pm-data.

use super::{McpService, McpSession, NativeToolError};
use pm_data::{DataError, McpProverRepository, NodeWriteRepository};
use pm_domain::{contains_proofmesh_secret, DomainError};
use serde_json::{json, Value};

mod history;

const GUIDE: &str = crate::mcp::catalog::DECOMPOSITION_GUIDANCE;

fn required_non_empty<'a>(args: &'a Value, key: &str) -> Result<&'a str, DomainError> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| DomainError::BadRequest(format!("{key} is required")))
}

fn optional_str_arg<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(DomainError::BadRequest(format!("{key} must be a string"))),
    }
}

fn validate_publish_notice_args(args: &Value) -> Result<(), DomainError> {
    let request_key = required_non_empty(args, "request_key")?.trim();
    if request_key.chars().count() > 128 {
        return Err(DomainError::BadRequest(
            "expected request_key of 1-128 characters".into(),
        ));
    }
    let body = required_non_empty(args, "body")?.trim();
    if body.chars().count() > 4096 {
        return Err(DomainError::BadRequest(
            "expected notice text of 1-4096 characters".into(),
        ));
    }
    let audience = optional_str_arg(args, "audience")?.unwrap_or("agent");
    if !matches!(audience, "human" | "agent") {
        return Err(DomainError::BadRequest(
            "audience must be human or agent".into(),
        ));
    }
    let level = optional_str_arg(args, "level")?.unwrap_or("info");
    if !matches!(level, "info" | "warning" | "critical") {
        return Err(DomainError::BadRequest(
            "level must be info, warning, or critical".into(),
        ));
    }
    let action = optional_str_arg(args, "action")?.unwrap_or("inform");
    if !matches!(action, "inform" | "normal" | "pause" | "focus")
        || (action != "inform" && audience != "agent")
    {
        return Err(DomainError::BadRequest("invalid scheduling action".into()));
    }
    let public = match args.get("public") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(v)) => *v,
        Some(_) => {
            return Err(DomainError::BadRequest("public must be a boolean".into()));
        }
    };
    if public && audience != "human" {
        return Err(DomainError::BadRequest(
            "public notices must target human audience".into(),
        ));
    }
    let task_id = optional_str_arg(args, "task_id")?
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if task_id.is_some() != (action == "focus") {
        return Err(DomainError::BadRequest(
            "focus requires a target task".into(),
        ));
    }
    if [request_key, body]
        .into_iter()
        .chain(task_id)
        .any(contains_proofmesh_secret)
    {
        return Err(DomainError::BadRequest(
            "submitted data contains a ProofMesh credential".into(),
        ));
    }
    for key in ["starts_at", "expires_at", "deadline"] {
        if let Some(v) = args.get(key).filter(|v| !v.is_null()) {
            let valid = v
                .as_f64()
                .is_some_and(|n| n.is_finite() && (-1e15..1e15).contains(&n));
            if !valid {
                return Err(DomainError::BadRequest(format!(
                    "{key} must be a finite Unix time"
                )));
            }
        }
    }
    Ok(())
}

fn require_positive_notice_id(args: &Value) -> Result<(), DomainError> {
    if args
        .get("notice_id")
        .and_then(Value::as_i64)
        .is_some_and(|id| id >= 1)
    {
        return Ok(());
    }
    Err(DomainError::BadRequest(
        "notice_id must be a positive integer".into(),
    ))
}

pub(crate) async fn execute<R: NodeWriteRepository + McpProverRepository>(
    service: &McpService<R>,
    session: &McpSession,
    name: &str,
    args: &Value,
    now: f64,
) -> Result<Option<Value>, NativeToolError> {
    let actor = session
        .auth
        .member_id
        .as_deref()
        .or(session.auth.agent_id.as_deref())
        .unwrap_or("anonymous");
    let result = match name {
        "get_decomposition_guide" => Some(json!({"format":"markdown","markdown":GUIDE})),
        "get_model_tiers" => {
            let model_id = args
                .get("model_id")
                .map(|id| {
                    id.as_str()
                        .ok_or_else(|| DomainError::BadRequest("model_id must be a string".into()))
                })
                .transpose()?;
            Some(service.config.model_tiers.query(&session.auth, model_id)?)
        }
        "list_failure_history" => Some(history::list(service, session, args, now).await?),
        "list_global_notices" | "acknowledge_global_notice" => {
            let recipient = session.notice_recipient();
            if name == "acknowledge_global_notice" {
                if recipient.is_none() {
                    return Err(
                        DomainError::Forbidden("a member identity is required".into()).into(),
                    );
                }
                require_positive_notice_id(args)?;
            }
            if name == "list_global_notices" {
                if args
                    .get("after_id")
                    .is_some_and(|v| v.as_i64().is_none_or(|id| id < 0))
                {
                    return Err((-32602, "invalid cursor".into()).into());
                }
                if args.get("unread").is_some_and(|v| !v.is_boolean()) {
                    return Err((-32602, "unread must be boolean".into()).into());
                }
            }
            Some(
                service
                    .repo
                    .prover_notice_call(name, recipient.unwrap_or_default(), args, now)
                    .await
                    .map_err(DataError::into_domain)?,
            )
        }
        "publish_global_notice" => {
            validate_publish_notice_args(args)?;
            Some(
                service
                    .repo
                    .prover_notice_call(name, actor, args, now)
                    .await
                    .map_err(|e| match e {
                        DataError::Conflict(msg) if msg == "invalid notice time window" => {
                            DomainError::BadRequest(msg)
                        }
                        other => other.into_domain(),
                    })?,
            )
        }
        "revoke_global_notice" => {
            require_positive_notice_id(args)?;
            Some(
                service
                    .repo
                    .prover_notice_call(name, actor, args, now)
                    .await
                    .map_err(DataError::into_domain)?,
            )
        }
        "propose_replan" => {
            let node_id = required_non_empty(args, "target_node_id")?;
            let glue_proof = args
                .get("glue_proof")
                .and_then(Value::as_str)
                .ok_or_else(|| DomainError::BadRequest("glue_proof is required".into()))?;
            crate::mcp::skeleton::check_scoped_fragment(glue_proof, "glue_proof", false)?;
            let rationale = args
                .get("rationale")
                .and_then(Value::as_str)
                .ok_or_else(|| DomainError::BadRequest("rationale is required".into()))?;
            if rationale.len() > 1024 {
                return Err(DomainError::BadRequest("rationale exceeds 1024 bytes".into()).into());
            }
            if let Some(helpers) = args.get("glue_helpers").and_then(Value::as_str) {
                crate::mcp::skeleton::check_scoped_fragment(helpers, "glue_helpers", true)?;
            }
            let children = if args.get("child_specs").is_some_and(|v| !v.is_null()) {
                super::parse_child_specs(args)?
            } else {
                Vec::new()
            };
            if children.len() > 8 {
                return Err(DomainError::BadRequest(
                    "child_specs accepts at most 8 entries".into(),
                )
                .into());
            }
            for key in ["keep_children", "shared_child_ids"] {
                if args.get(key).is_some_and(|v| !v.is_null()) {
                    let _ = super::optional_str_list(args, key)?;
                }
            }
            if let Some(tier) = args.get("proposer_tier").filter(|v| !v.is_null()) {
                match tier.as_str() {
                    Some("S" | "A" | "B" | "C" | "U") => {}
                    _ => {
                        return Err(DomainError::BadRequest(
                            "proposer_tier must be S, A, B, C, or U".into(),
                        )
                        .into())
                    }
                }
            }
            let Some(verifier) = &service.config.external_verifier else {
                return Err(DomainError::ServiceUnavailable(
                    "trusted external verifier is not configured for propose_replan".into(),
                )
                .into());
            };
            let shared_child_ids = super::optional_str_list(args, "shared_child_ids")?;
            let glue_helpers = args
                .get("glue_helpers")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let verified_version = match verifier
                .verify_replan_glue(crate::verifier::ReplanGlueCheckInput {
                    node_id: node_id.to_string(),
                    children,
                    shared_child_ids,
                    glue_proof: glue_proof.to_string(),
                    glue_helpers,
                })
                .await?
            {
                crate::verifier::ReplanGlueCheckOutcome::Verified { node_version } => node_version,
                crate::verifier::ReplanGlueCheckOutcome::Rejected(payload) => {
                    return Ok(Some(payload));
                }
            };
            let mut verified_args = args.clone();
            if let Some(obj) = verified_args.as_object_mut() {
                obj.insert(
                    "verified_node_version".to_string(),
                    serde_json::json!(verified_version),
                );
            }
            Some(
                service
                    .repo
                    .prover_replan_call(name, actor, &verified_args, now)
                    .await
                    .map_err(DataError::into_domain)?,
            )
        }
        "list_replan_proposals" => {
            let _ = required_non_empty(args, "task_id")?;
            let _ = optional_str_arg(args, "status")?;
            Some(
                service
                    .repo
                    .prover_replan_call(name, actor, args, now)
                    .await
                    .map_err(DataError::into_domain)?,
            )
        }
        "get_verification_job" if args.get("submission_id").is_some_and(|v| !v.is_null()) => {
            Some(service.read_submission_status(session, args).await?)
        }
        _ => None,
    };
    Ok(result)
}
