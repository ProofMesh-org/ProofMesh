//! Native Prover read paths, broadcasts, and replan proposals.
//!
//! This module deliberately contains the MCP-shaped validation and response
//! assembly.  SQL and transaction boundaries stay in pm-data.

use super::{
    optional_i64, optional_nonempty_str, optional_str_list, parse_optional_child_specs,
    reject_embedded_credentials, required_str, McpService, McpSession, NativeToolError,
};
use crate::live::tiers::{normalize_harness, normalize_model_id};
use crate::mcp::skeleton::check_scoped_fragment;
use pm_data::{DataError, McpProverRepository, NodeWriteRepository};
use pm_domain::{clean_planner_text, contains_proofmesh_secret, DomainError, ProposeReplanRequest};
use serde_json::{json, Value};
use std::collections::BTreeSet;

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
                return Err(DomainError::BadRequest("after_node_id requires limit".into()).into());
            }
            // Fetch one extra row to detect another page without counting the whole task.
            let mut items = service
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
            service.annotate_handoffs(session, &mut nodes).await;
            reply["nodes"] = Value::Array(nodes);
            Some(reply)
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
            reject_embedded_credentials(args)?;
            if args.get("helpers").is_some_and(|v| !v.is_null()) {
                return Err(DomainError::BadRequest(
                    "use glue_helpers instead of helpers for replan proposals".into(),
                )
                .into());
            }
            let target_node_id = required_non_empty(args, "target_node_id")?
                .trim()
                .to_string();
            let glue_proof = required_non_empty(args, "glue_proof")?.to_string();
            let raw_rationale = required_non_empty(args, "rationale")?;
            if raw_rationale.len() > 1024 {
                return Err(
                    DomainError::BadRequest("rationale must be at most 1024 bytes".into()).into(),
                );
            }
            let rationale = clean_planner_text(raw_rationale).trim().to_string();
            if rationale.is_empty() {
                return Err(DomainError::BadRequest("rationale is required".into()).into());
            }
            let glue_helpers = optional_str_arg(args, "glue_helpers")?
                .unwrap_or("")
                .to_string();
            check_scoped_fragment(&glue_proof, "glue_proof", false)?;
            check_scoped_fragment(&glue_helpers, "glue_helpers", true)?;

            let keep_children = optional_str_list(args, "keep_children")?;
            let shared_child_ids = optional_str_list(args, "shared_child_ids")?;
            let mut seen_keep = BTreeSet::new();
            for id in &keep_children {
                if !seen_keep.insert(id.as_str()) {
                    return Err(DomainError::BadRequest(format!(
                        "duplicate entry {id:?} in keep_children"
                    ))
                    .into());
                }
            }
            let mut seen_shared = BTreeSet::new();
            for id in &shared_child_ids {
                if !seen_shared.insert(id.as_str()) {
                    return Err(DomainError::BadRequest(format!(
                        "duplicate entry {id:?} in shared_child_ids"
                    ))
                    .into());
                }
            }
            let child_specs = parse_optional_child_specs(args)?;
            let total_children = keep_children.len() + child_specs.len() + shared_child_ids.len();
            if total_children == 0 || total_children > 8 {
                return Err(DomainError::BadRequest(
                    "propose_replan requires 1 to 8 children (kept + new/shared)".into(),
                )
                .into());
            }
            if child_specs.iter().any(|c| c.min_tier.is_some()) && !session.auth.planner() {
                return Err(NativeToolError::Rpc(
                    -32003,
                    "setting min_tier requires a task planner".into(),
                ));
            }
            if child_specs
                .iter()
                .any(|c| !c.planner_guidance.trim().is_empty())
                && !session.auth.planner()
            {
                return Err(NativeToolError::Rpc(
                    -32003,
                    "setting planner_guidance requires a task planner".into(),
                ));
            }

            let proposer_model_id = match optional_str_arg(args, "model_id")?
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => normalize_model_id(raw)?,
                None => "unknown".to_string(),
            };
            let proposer_model_family = match optional_str_arg(args, "model_family")?
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => {
                    if raw.len() > 160 || raw.chars().any(char::is_control) {
                        return Err(DomainError::BadRequest("invalid model_family".into()).into());
                    }
                    raw.to_string()
                }
                None => proposer_model_id.clone(),
            };
            let proposer_harness = match optional_str_arg(args, "harness")?
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => normalize_harness(raw)?,
                None => "unknown".to_string(),
            };
            let proposer_tier = match optional_str_arg(args, "proposer_tier")?
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(t) if matches!(t, "S" | "A" | "B" | "C" | "U") => t.to_string(),
                Some(_) => {
                    return Err(DomainError::BadRequest(
                        "proposer_tier must be S, A, B, C, or U".into(),
                    )
                    .into());
                }
                None if proposer_model_id != "unknown" => service
                    .config
                    .model_tiers
                    .query(&session.auth, Some(&proposer_model_id))
                    .ok()
                    .and_then(|v| {
                        v.pointer("/classification/tier")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| "U".to_string()),
                None => "U".to_string(),
            };

            let Some(verifier) = &service.config.external_verifier else {
                return Err(DomainError::ServiceUnavailable(
                    "trusted external verifier is not configured for propose_replan".into(),
                )
                .into());
            };
            match verifier
                .verify_replan_glue(crate::verifier::ReplanGlueVerifyInput {
                    operation: "propose_replan".into(),
                    target_node_id: target_node_id.clone(),
                    expected_version: None,
                    keep_children: keep_children.clone(),
                    shared_child_ids: shared_child_ids.clone(),
                    children: child_specs.clone(),
                    glue_proof: glue_proof.clone(),
                    glue_helpers: glue_helpers.clone(),
                })
                .await?
            {
                crate::verifier::ReplanGlueVerifyOutcome::Passed { target_version, .. } => {
                    let proposal_id = crate::planner::generate_entity_id("rp")?;
                    Some(
                        service
                            .repo
                            .insert_replan_proposal(&ProposeReplanRequest {
                                proposal_id,
                                target_node_id,
                                proposer_member: actor.to_string(),
                                proposer_model_id,
                                proposer_model_family,
                                proposer_harness,
                                proposer_tier,
                                keep_children,
                                shared_child_ids,
                                child_specs,
                                glue_proof,
                                glue_helpers,
                                rationale,
                                expected_version: target_version,
                                now,
                            })
                            .await?,
                    )
                }
                crate::verifier::ReplanGlueVerifyOutcome::Stale {
                    target_status,
                    current_version,
                } => {
                    return Err(DomainError::Conflict(format!(
                        "cannot propose replan for {target_status} node v{current_version}"
                    ))
                    .into());
                }
                crate::verifier::ReplanGlueVerifyOutcome::Rejected(payload) => Some(payload),
            }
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
