//! Native Prover read paths, broadcasts, and replan proposals.
//!
//! This module deliberately contains the MCP-shaped validation and response
//! assembly.  SQL and transaction boundaries stay in pm-data.

use super::{McpService, McpSession, NativeToolError};
use crate::live::tiers::tier_catalog_payload;
use pm_data::{McpProverRepository, NodeWriteRepository};
use serde_json::{json, Value};

mod history;

const GUIDE: &str = crate::mcp::catalog::DECOMPOSITION_GUIDANCE;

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
            json!({"target_node_id":{"type":"string"},"glue_proof":{"type":"string"},"rationale":{"type":"string"},"child_specs":{"type":"array"},"keep_children":{"type":"array"},"shared_child_ids":{"type":"array"},"glue_helpers":{"type":"string"},"model_id":{"type":"string"},"model_family":{"type":"string"},"harness":{"type":"string"}})
        }
        "list_replan_proposals" => {
            json!({"task_id":{"type":"string"},"status":{"type":"string","enum":["PENDING","APPROVED","REJECTED","SUPERSEDED"]}})
        }
        "review_replan_proposal" => {
            json!({"proposal_id":{"type":"string"},"decision":{"type":"string","enum":["approve","reject"]},"review_note":{"type":"string"},"small_case":{"type":"string"},"counterexample":{"type":"string"}})
        }
        "replan_node" => {
            json!({"node_id":{"type":"string","minLength":1},"new_statement":{"type":"string"},"child_specs":{"type":"array","maxItems":8},"glue_proof":{"type":"string"},"proof_body":{"type":"string"},"keep_children":{"type":"array","items":{"type":"string"}}})
        }
        "review_count_counterexample" => {
            json!({"node_id":{"type":"string","minLength":1},"failure_id":{"type":"integer","minimum":1},"decision":{"type":"string","enum":["confirm","dismiss"]},"review_note":{"type":"string","minLength":1,"maxLength":2048}})
        }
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
        _ => json!([]),
    };
    schema["required"] = required;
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
            let mut payload = tier_catalog_payload(&[]);
            if let Some(model_id) = args.get("model_id").and_then(Value::as_str) {
                let normalized = crate::live::tiers::normalize_model_id(model_id)?;
                payload["classification"] = crate::live::tiers::classify_model(&normalized, &[]);
            } else if args.get("model_id").is_some() {
                return Err(
                    pm_domain::DomainError::BadRequest("model_id must be a string".into()).into(),
                );
            }
            Some(payload)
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
