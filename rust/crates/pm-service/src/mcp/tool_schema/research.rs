//! Upstream-only contracts from the last Python host (d5cd8cf,
//! proofmesh/{rpc,service,exploration}.py). Discovery does not change routing.

use super::{
    bounded, child_spec, clearable_tier, helpers, member_id, model_id, modules, nonempty,
    positive_id, proof, retained_ids, Contract, NODE_DIFFICULTIES,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn page_limit() -> Value {
    json!({"type":"integer","minimum":1,"maximum":100,"default":30})
}

pub(super) fn contract(name: &str) -> Contract {
    match name {
        "run_red_team_audit" => (
            "Audit a stored proof tree or a proposed decomposition for structural problems without changing it.",
            &["task_id"], json!({
                "task_id":nonempty(), "node_id":nonempty(),
                "child_specs":{"type":"array","maxItems":8,"items":child_spec()},
                "keep_children":retained_ids(), "glue_proof":helpers(),
            }),
        ),
        "get_metacognition_report" => (
            "Read a task's planning signals, repeated failures and suggested actions when monitoring is enabled.",
            &["task_id"], json!({
                "task_id":nonempty(), "detail":{"type":"string","enum":["summary","full"],"default":"summary"},
            }),
        ),
        "reflect_route" => (
            "Assess route risk, proof attempts and verifier health for a task or node without changing dispatch.",
            &["task_id"], json!({
                "task_id":nonempty(), "node_id":nonempty(),
                "max_findings":{"type":"integer","minimum":1,"maximum":10,"default":3},
                "has_human_lead":{"type":"boolean"},
            }),
        ),
        "list_exploration" => (
            "Read research orders, events and decisions. Page orders with after_work_id and events with since_id.",
            &[], json!({
                "task_id":nonempty(), "work_id":positive_id(),
                "since_id":{"type":"integer","minimum":0,"maximum":i64::MAX,"default":0},
                "limit":page_limit(), "decisions_only":{"type":"boolean","default":false},
                "after_work_id":{"type":"integer","minimum":0,"maximum":i64::MAX,"default":0},
            }),
        ),
        "claim_next_exploration" => (
            "Lease the next eligible research order, optionally for a specific task. Supply the actual model ID for tier checks.",
            &["agent_id"], json!({
                "agent_id":nonempty(), "task_id":nonempty(), "model_id":model_id(), "harness":{"type":"string"},
            }),
        ),
        "claim_exploration" => (
            "Lease a research order by work ID, within its time budget and model tier requirements.",
            &["work_id","agent_id"], json!({
                "work_id":positive_id(), "agent_id":nonempty(),
                "available_minutes":{"type":"integer","minimum":1,"maximum":1440},
                "token_budget":{"type":"integer","description":"Legacy, ignored."},
                "model_id":model_id(), "harness":{"type":"string"},
            }),
        ),
        "read_exploration_context" => (
            "Read the leased research target's Lean template and a page of its subtree.",
            &["work_id","agent_id","epoch"], json!({
                "work_id":positive_id(), "agent_id":nonempty(), "epoch":positive_id(),
                "node_id":nonempty(), "after_node_id":nonempty(), "limit":page_limit(),
            }),
        ),
        "guide_exploration_node" => (
            "Update guidance or routing for a node at the expected version within a granted research subtree.",
            &["work_id","agent_id","epoch","node_id","version"], json!({
                "work_id":positive_id(), "agent_id":nonempty(), "epoch":positive_id(),
                "node_id":nonempty(), "version":positive_id(), "guidance":bounded(4096),
                "difficulty":{"type":"string","enum":NODE_DIFFICULTIES},
                "min_tier":clearable_tier(), "preferred_tier":clearable_tier(),
            }),
        ),
        "renew_exploration" => (
            "Extend a research lease within its original deadline.",
            &["work_id","agent_id","epoch"], json!({
                "work_id":positive_id(), "agent_id":nonempty(), "epoch":positive_id(),
            }),
        ),
        "publish_exploration" => (
            "Record a research finding or obstacle. Use the handoff category to release the lease.",
            &["work_id","agent_id","epoch","content"], json!({
                "work_id":positive_id(), "agent_id":nonempty(), "epoch":positive_id(), "content":bounded(4096),
                "category":{"type":"string","enum":["conjecture","observation","question","checkpoint",
                                                     "blocked","complete","handoff"],"default":"conjecture"},
                "target_work":positive_id(), "source_event":positive_id(), "obstacle":bounded(256),
                "tokens_used":{"type":"integer","minimum":0,"maximum":i32::MAX},
                "model_id":model_id(), "harness":{"type":"string"},
            }),
        ),
        "check_exploration" => (
            "Run a budgeted Lean check against the research target without claiming a proof node.",
            &["work_id","agent_id","epoch","proof_body"], json!({
                "work_id":positive_id(), "agent_id":nonempty(), "epoch":positive_id(),
                "proof_body":proof(), "helpers":helpers(), "strict":{"type":"boolean","default":false},
                "imports":modules(),
            }),
        ),
        "submit_exploration_candidate" => (
            "Save an immutable candidate decomposition for review on the leased research order.",
            &["work_id","agent_id","epoch","rationale","child_specs","glue_proof"], json!({
                "work_id":positive_id(), "agent_id":nonempty(), "epoch":positive_id(),
                "rationale":bounded(4096),
                "child_specs":{"type":"array","minItems":1,"maxItems":8,"items":child_spec()},
                "glue_proof":proof(), "glue_helpers":helpers(),
                "target_node_id":nonempty(), "keep_children":retained_ids(),
            }),
        ),
        "apply_exploration_candidate" => (
            "Apply a candidate with a delegated execution grant and epoch, or as a manager under the host approval policy.",
            &["work_id","agent_id","candidate_id"], json!({
                "work_id":positive_id(), "agent_id":nonempty(), "candidate_id":positive_id(), "epoch":positive_id(),
            }),
        ),
        "resume_exploration" => (
            "Reopen a closed non-gateway research order, preserving its history.",
            &["work_id","agent_id","reason"], json!({
                "work_id":positive_id(), "agent_id":nonempty(), "reason":bounded(4096),
                "token_budget":{"type":"integer","description":"Legacy, ignored."},
            }),
        ),
        "close_exploration" => (
            "Close a non-gateway research order and record the reason.",
            &["work_id","agent_id","reason"], json!({
                "work_id":positive_id(), "agent_id":nonempty(), "reason":bounded(4096),
            }),
        ),
        "delegate_exploration" => (
            "Delegate research directions for a task node. Subtree operations require a named assignee.",
            &["task_id","node_id","agent_id","directions"], json!({
                "task_id":nonempty(), "node_id":nonempty(), "agent_id":nonempty(),
                "directions":{"type":"array","items":bounded(4096),"minItems":1,"maxItems":8},
                "assigned_to":member_id(), "allow_apply":{"type":"boolean","default":false},
                "available_minutes":{"type":"integer","minimum":1,"maximum":1440,"default":30},
                "token_budget":{"type":"integer","description":"Legacy, ignored."},
                "operations":{"type":"array","maxItems":3,"items":{"type":"string","enum":["adopt","guide","route"]}},
            }),
        ),
        "review_exploration_candidate" => (
            "Return the latest candidate for revision or reject it and record a review note.",
            &["work_id","agent_id","candidate_id","action","review_note"], json!({
                "work_id":positive_id(), "agent_id":nonempty(), "candidate_id":positive_id(),
                "action":{"type":"string","enum":["return","reject"]}, "review_note":bounded(4096),
            }),
        ),
        "resolve_exploration" => (
            "Record a resolution for a shared research obstacle by decision ID.",
            &["decision_id","agent_id","resolution"], json!({
                "decision_id":positive_id(), "agent_id":nonempty(), "resolution":bounded(4096),
            }),
        ),
        _ => unreachable!("missing MCP tool contract for {name}"),
    }
}

pub(super) fn scope_schema(name: &str, schema: &mut Value, handoff: bool) {
    const EXCLUDED_ON_HANDOFF: &[&str] = &["obstacle", "target_work", "source_event"];
    let key = match name {
        "list_exploration" => "work_id",
        "apply_exploration_candidate" => "epoch",
        "publish_exploration" if handoff => {
            let props = schema["properties"].as_object_mut().unwrap();
            props.insert(
                "category".into(),
                json!({"type":"string","enum":["handoff"]}),
            );
            for key in EXCLUDED_ON_HANDOFF {
                props.remove(*key);
            }
            "category"
        }
        _ => return,
    };
    if schema["properties"].get(key).is_none() {
        schema["properties"][key] = positive_id();
    }
    let required = schema["required"].as_array_mut().unwrap();
    if handoff && name == "publish_exploration" {
        required.retain(|v| !v.as_str().is_some_and(|k| EXCLUDED_ON_HANDOFF.contains(&k)));
    }
    if !required.iter().any(|v| v == key) {
        required.push(json!(key));
    }
}

/// Keep the authenticated upstream's selection, order and usable declarations.
/// Older hosts may return placeholders or partially typed exploration schemas.
/// In that case use the known contract, never an untyped array item or a guess.
pub fn complete_research_catalog(tools: &mut [Value], delegated: bool) {
    use crate::mcp::catalog::{RESEARCH_PLANNER_TOOLS, RESEARCH_TOOLS};

    let handoff = delegated
        && tools.len() == 2
        && tools.iter().any(|t| t["name"] == "list_exploration")
        && tools.iter().any(|t| t["name"] == "publish_exploration");
    for tool in tools {
        let Some(name) = tool["name"].as_str() else {
            continue;
        };
        if !RESEARCH_TOOLS.contains(&name)
            && !RESEARCH_PLANNER_TOOLS.contains(&name)
            && !(delegated && name == "get_decomposition_guide")
        {
            continue;
        }
        let missing_description = tool["description"]
            .as_str()
            .is_none_or(|s| s.trim().is_empty());
        let schema = &tool["inputSchema"];
        let invalid_schema = schema["type"] != "object"
            || !schema["required"].is_array()
            || !usable_schema(schema, name == "get_decomposition_guide");
        let name = name.to_owned();
        if missing_description || invalid_schema {
            let (description, required, properties) = super::contract(&name, true);
            if missing_description {
                tool["description"] = json!(description);
            }
            if invalid_schema {
                tool["inputSchema"] =
                    json!({"type":"object","properties":properties,"required":required});
            }
        }
        if delegated {
            scope_schema(&name, &mut tool["inputSchema"], handoff);
        }
    }
}

// Accept only schemas whose nested containers we can inspect. In particular,
// a missing type, an arbitrary composition or items: {} is not a safe fallback.
fn usable_schema(schema: &Value, allow_empty: bool) -> bool {
    let Some(node) = schema.as_object() else {
        return false;
    };
    let Some(ty) = schema["type"].as_str() else {
        return false;
    };
    if !node.iter().all(|(key, value)| match key.as_str() {
        "type" | "description" | "title" => value.is_string(),
        "enum" => {
            ty == "string"
                && value.as_array().is_some_and(|v| {
                    !v.is_empty()
                        && v.iter().all(Value::is_string)
                        && schema.get("default").is_none_or(|d| v.contains(d))
                })
        }
        "default" => match ty {
            "boolean" => value.is_boolean(),
            "integer" => value.is_i64(),
            "number" => value.is_number(),
            "string" => value.is_string(),
            _ => false,
        },
        "minItems" | "maxItems" => ty == "array" && value.is_u64(),
        "items" => ty == "array",
        "properties" | "required" | "additionalProperties" => ty == "object",
        "minProperties" | "maxProperties" => ty == "object" && value.is_u64(),
        "minLength" | "maxLength" => ty == "string" && value.is_u64(),
        "pattern" => ty == "string" && value.is_string(),
        "minimum" | "maximum" => matches!(ty, "integer" | "number") && value.is_number(),
        _ => false,
    }) {
        return false;
    }
    match ty {
        "object" => {
            let Some(properties) = schema["properties"].as_object() else {
                return false;
            };
            (allow_empty || !properties.is_empty())
                && properties.values().all(|v| usable_schema(v, false))
                && schema.get("required").is_none_or(|v| {
                    v.as_array().is_some_and(|keys| {
                        let mut seen = BTreeSet::new();
                        keys.iter().all(|k| {
                            k.as_str()
                                .is_some_and(|k| seen.insert(k) && properties.contains_key(k))
                        })
                    })
                })
                && schema
                    .get("additionalProperties")
                    .is_none_or(|v| v.is_boolean() || usable_schema(v, false))
        }
        "array" => usable_schema(&schema["items"], false),
        "string" | "integer" | "number" | "boolean" => true,
        _ => false,
    }
}
