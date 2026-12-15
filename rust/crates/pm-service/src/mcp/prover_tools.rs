//! Native Prover read paths, broadcasts, and replan proposals.
//!
//! This module deliberately contains the MCP-shaped validation and response
//! assembly.  SQL and transaction boundaries stay in pm-data.

use super::{McpService, McpSession, NativeToolError};
use pm_data::{McpProverRepository, NodeWriteRepository};
use pm_domain::{DISPATCH_PAUSE_CATEGORIES, MODEL_TIERS, NODE_DIFFICULTIES};
use serde_json::{json, Value};

mod history;

const GUIDE: &str = crate::mcp::catalog::DECOMPOSITION_GUIDANCE;

/// Item schema for one child node specification in `propose_replan`,
/// mirroring the upstream `CHILD_SCHEMA` also published for
/// `submit_exploration_candidate.child_specs.items`.
fn child_spec_schema() -> Value {
    json!({
        "type": "object",
        "required": ["node_id", "statement"],
        "additionalProperties": false,
        "properties": {
            "node_id": {"type": "string"},
            "statement": {"type": "string"},
            "difficulty": {"type": "string", "enum": NODE_DIFFICULTIES},
            "min_tier": {"type": "string", "enum": MODEL_TIERS},
            "preferred_tier": {"type": "string", "enum": MODEL_TIERS},
            "hypothesis_changes": {
                "type": "array",
                "maxItems": 8,
                "description": "Author-supplied changes to parent conditions in this child. Explain intentional generalizations.",
                "items": {
                    "type": "object",
                    "required": ["kind"],
                    "additionalProperties": false,
                    "properties": {
                        "kind": {"type": "string", "enum": ["added", "removed", "weakened"]},
                        "before": {"type": "string", "maxLength": 512},
                        "after": {"type": "string", "maxLength": 512},
                        "generalization_reason": {"type": "string", "maxLength": 512},
                    },
                },
            },
            "imports": {"type": "array", "items": {"type": "string"}},
            "depends_on": {"type": "array", "items": {"type": "string"}},
        },
    })
}

/// Planner-side child schema (`replan_node`) adds authoritative guidance and
/// initial dispatch pause metadata, matching the upstream `PLANNER_CHILD_SCHEMA`.
fn planner_child_spec_schema() -> Value {
    let mut schema = child_spec_schema();
    let properties = schema["properties"]
        .as_object_mut()
        .expect("child spec schema properties are an object");
    properties.insert(
        "planner_guidance".into(),
        json!({
            "type": "string",
            "maxLength": 4096,
            "description": "Authoritative mathematical guidance written in the same transaction as the child.",
        }),
    );
    properties.insert(
        "dispatch_paused".into(),
        json!({
            "type": "boolean",
            "description": "Create the child with dispatch paused so it cannot be claimed before Planner review.",
        }),
    );
    properties.insert(
        "pause_category".into(),
        json!({"type": "string", "enum": DISPATCH_PAUSE_CATEGORIES}),
    );
    properties.insert(
        "pause_reason".into(),
        json!({"type": "string", "maxLength": 512}),
    );
    schema
}

pub(crate) fn input_schema(name: &str) -> Value {
    let properties = match name {
        "get_model_tiers" => json!({"model_id":{"type":"string"}}),
        "list_failure_history" => json!({
            "task_id":{"type":"string","minLength":1,"maxLength":512},
            "node_id":{"type":"string","minLength":1,"maxLength":128},
            "version":{"type":"integer","minimum":1,"maximum":i64::MAX},
            "failure_class":{"type":"string","enum":super::FAILURE_CLASSES},
            "strategy_fingerprint":{"type":"string","maxLength":96},
            "limit":{"type":"integer","minimum":1,"maximum":50,"default":20},
            "before_id":{"type":"integer","minimum":1,"maximum":i64::MAX},
        }),
        "list_global_notices" => {
            json!({"after_id":{"type":"integer","minimum":0},"unread":{"type":"boolean"}})
        }
        "acknowledge_global_notice" | "revoke_global_notice" => {
            json!({"notice_id":{"type":"integer","minimum":1}})
        }
        "publish_global_notice" => {
            json!({"request_key":{"type":"string","minLength":1,"maxLength":128},"body":{"type":"string","minLength":1,"maxLength":4096},"audience":{"type":"string","enum":["human","agent"]},"level":{"type":"string","enum":["info","warning","critical"]},"public":{"type":"boolean"},"action":{"type":"string","enum":["inform","normal","pause","focus"]},"task_id":{"type":"string"},"starts_at":{"type":"number"},"expires_at":{"type":"number"},"deadline":{"type":"number"}})
        }
        "propose_replan" => {
            json!({
                "target_node_id":{"type":"string"},
                "glue_proof":{"type":"string"},
                "rationale":{"type":"string"},
                "child_specs":{"type":"array","items":child_spec_schema(),"minItems":0,"maxItems":8},
                "keep_children":{"type":"array","items":{"type":"string"},"maxItems":8,"uniqueItems":true},
                "shared_child_ids":{
                    "type":"array","maxItems":8,"uniqueItems":true,
                    "items":{"anyOf":[
                        {"type":"string"},
                        {
                            "type":"object",
                            "required":["node_id","version"],
                            "properties":{"node_id":{"type":"string"},"version":{"type":"integer","minimum":1}},
                            "additionalProperties":false
                        }
                    ]}
                },
                "glue_helpers":{"type":"string"},
                "model_id":{"type":"string"},
                "model_family":{"type":"string"},
                "harness":{"type":"string"}
            })
        }
        "list_replan_proposals" => {
            json!({"task_id":{"type":"string"},"status":{"type":"string","enum":["PENDING","APPROVED","REJECTED","SUPERSEDED"]}})
        }
        "review_replan_proposal" => {
            json!({"proposal_id":{"type":"string"},"decision":{"type":"string","enum":["approve","reject"]},"review_note":{"type":"string"},"small_case":{"type":"string"},"counterexample":{"type":"string"}})
        }
        "replan_node" => {
            json!({"node_id":{"type":"string","minLength":1},"new_statement":{"type":"string"},"child_specs":{"type":"array","items":planner_child_spec_schema(),"minItems":0,"maxItems":8},"glue_proof":{"type":"string"},"proof_body":{"type":"string"},"keep_children":{"type":"array","items":{"type":"string"},"maxItems":8,"uniqueItems":true}})
        }
        "review_count_counterexample" => {
            json!({"node_id":{"type":"string","minLength":1},"failure_id":{"type":"integer","minimum":1},"decision":{"type":"string","enum":["confirm","dismiss"]},"review_note":{"type":"string","minLength":1,"maxLength":2048}})
        }
        "search_toolkit_catalog" => json!({
            "query":{"type":"string","minLength":1,"maxLength":256},
            "task_id":{"type":"string","minLength":1,"maxLength":512},
            "kind":{"type":"string","enum":["kit","barrier","literature","research"]},
            "stage":{"type":"string","minLength":1,"maxLength":128},
            "only_importable":{"type":"boolean","default":false},
            "limit":{"type":"integer","minimum":1,"maximum":20,"default":5},
            "offset":{"type":"integer","minimum":0,"default":0},
            "family_id":{"type":"string","minLength":1,"maxLength":128},
            "parity_class":{"type":"string","enum":super::promotion_gate::PARITY_CLASSES},
            "shift_regime":{"type":"string","enum":super::promotion_gate::SHIFT_REGIMES},
            "representation_kind":{"type":"string","enum":super::promotion_gate::REPRESENTATION_KINDS},
            "target_shift_regime":{"type":"string","enum":super::promotion_gate::SHIFT_REGIMES},
        }),
        "check_route_barriers" => json!({
            "route_description":{"type":"string","minLength":1,"maxLength":4096},
            "route_id":{"type":"string","minLength":1,"maxLength":128},
            "parity_class":{"type":"string","enum":super::promotion_gate::PARITY_CLASSES},
            "shift_regime":{"type":"string","enum":super::promotion_gate::SHIFT_REGIMES},
        }),
        "validate_parity_promotion" => json!({
            "candidate":{"description":"Promotion candidate JSON object, or its JSON text as a string.","anyOf":[{"type":"object"},{"type":"string","minLength":1,"maxLength":65536}]},
            "candidate_json":{"type":"string","minLength":1,"maxLength":65536},
            "active_task_family_ids":{"type":"array","items":{"type":"string","minLength":1,"maxLength":128},"maxItems":256},
        }),
        _ => json!({}),
    };
    let mut schema = json!({"type":"object","properties":properties});
    let required = match name {
        "list_failure_history" => json!(["task_id"]),
        "acknowledge_global_notice" | "revoke_global_notice" => json!(["notice_id"]),
        "publish_global_notice" => json!(["request_key", "body"]),
        "propose_replan" => json!(["target_node_id", "glue_proof", "rationale"]),
        "list_replan_proposals" => json!(["task_id"]),
        "review_replan_proposal" => json!(["proposal_id", "decision"]),
        "replan_node" => json!(["node_id"]),
        "review_count_counterexample" => {
            json!(["node_id", "failure_id", "decision", "review_note"])
        }
        "search_toolkit_catalog" => json!(["query"]),
        _ => json!([]),
    };
    schema["required"] = required;
    if name == "check_route_barriers" {
        schema["anyOf"] = json!([
            {"required": ["route_description"]},
            {"required": ["route_id"]},
        ]);
    }
    if name == "validate_parity_promotion" {
        schema["anyOf"] = json!([
            {"required": ["candidate"]},
            {"required": ["candidate_json"]},
        ]);
    }
    schema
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
                    id.as_str().ok_or_else(|| {
                        pm_domain::DomainError::BadRequest("model_id must be a string".into())
                    })
                })
                .transpose()?;
            Some(service.config.model_tiers.query(&session.auth, model_id)?)
        }
        "list_failure_history" => Some(history::list(service, session, args, now).await?),
        "list_global_notices" | "acknowledge_global_notice" => Some(
            service
                .repo
                .prover_notice_call(name, actor, args, now)
                .await
                .map_err(pm_data::DataError::into_domain)?,
        ),
        "publish_global_notice" | "revoke_global_notice" => Some(
            service
                .repo
                .prover_notice_call(name, actor, args, now)
                .await
                .map_err(pm_data::DataError::into_domain)?,
        ),
        "propose_replan" | "list_replan_proposals" | "review_replan_proposal" => Some(
            service
                .repo
                .prover_replan_call(name, actor, args, now)
                .await
                .map_err(pm_data::DataError::into_domain)?,
        ),
        _ => None,
    };
    Ok(result)
}
