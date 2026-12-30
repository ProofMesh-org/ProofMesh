use super::{optional_str_arg, required_non_empty, McpService, McpSession, NativeToolError};
use crate::live::tiers::{normalize_harness, normalize_model_id};
use crate::mcp::skeleton::check_scoped_fragment;
use crate::mcp::{optional_str_list, parse_optional_child_specs, reject_embedded_credentials};
use pm_data::{DataError, McpProverRepository, NodeWriteRepository};
use pm_domain::{clean_planner_text, DomainError, ProposeReplanRequest};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(super) async fn propose<R: NodeWriteRepository + McpProverRepository>(
    service: &McpService<R>,
    session: &McpSession,
    actor: &str,
    args: &Value,
    now: f64,
) -> Result<Value, NativeToolError> {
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
        return Err(DomainError::BadRequest("rationale must be at most 1024 bytes".into()).into());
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
    let mut seen_children = BTreeSet::new();
    for spec in &child_specs {
        if !seen_children.insert(spec.node_id.as_str()) {
            return Err(DomainError::BadRequest(format!(
                "duplicate child_specs node_id {:?}",
                spec.node_id
            ))
            .into());
        }
    }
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
            return Err(
                DomainError::BadRequest("proposer_tier must be S, A, B, C, or U".into()).into(),
            );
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
            actor: pm_domain::PlannerActor {
                role: session.auth.primary_role.clone().unwrap_or_default(),
                member_id: session.auth.member_id.clone(),
            },
            agent_id: session.auth.agent_id.clone(),
            instance_session: session.instance_session.clone(),
            now,
            operation_id: None,
            proposal_id: None,
            proposal_proposer: None,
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
        crate::verifier::ReplanGlueVerifyOutcome::Passed {
            target_version,
            context_digest,
            job_id,
            ..
        } => {
            // Two callers may observe the same pass. Bind the proposal
            // to both the verified job and the non-Lean proposal fields.
            let proposal_id = if let Some(id) = job_id {
                use sha2::{Digest, Sha256};
                let key = json!([
                    id,
                    actor,
                    proposer_model_id,
                    proposer_model_family,
                    proposer_harness,
                    proposer_tier,
                    rationale
                ]);
                format!("rp_{}", &hex::encode(Sha256::digest(key.to_string()))[..32])
            } else {
                crate::planner::generate_entity_id("rp")?
            };
            Ok(service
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
                    expected_context_digest: context_digest,
                    now,
                })
                .await?)
        }
        crate::verifier::ReplanGlueVerifyOutcome::Stale {
            target_status,
            current_version,
        } => Err(DomainError::Conflict(format!(
            "cannot propose replan for {target_status} node v{current_version}"
        ))
        .into()),
        crate::verifier::ReplanGlueVerifyOutcome::Pending(payload)
        | crate::verifier::ReplanGlueVerifyOutcome::Rejected(payload) => Ok(payload),
    }
}

pub(super) async fn list<R: NodeWriteRepository + McpProverRepository>(
    service: &McpService<R>,
    args: &Value,
) -> Result<Value, NativeToolError> {
    let task_id = required_non_empty(args, "task_id")?.trim();
    let status = optional_str_arg(args, "status")?
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(st) = status {
        if !matches!(st, "PENDING" | "APPROVED" | "REJECTED" | "SUPERSEDED") {
            return Err(DomainError::BadRequest(
                "status must be PENDING, APPROVED, REJECTED, or SUPERSEDED".into(),
            )
            .into());
        }
    }
    let proposals = service
        .repo
        .list_replan_proposals(task_id, status)
        .await
        .map_err(DataError::into_domain)?;
    Ok(json!({"task_id": task_id, "proposals": proposals}))
}
