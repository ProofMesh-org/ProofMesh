//! Orthogonal MCP tool resolution (#876 / #975).
//!
//! Translates the 15 canonical orthogonal tools advertised by `tools/list` into
//! their underlying native handler names and normalized arguments without
//! duplicating validation or business logic.

use std::borrow::Cow;

use pm_domain::DomainError;
use serde_json::{Map, Value};

/// Resolved underlying native tool target and normalized argument object.
pub(super) struct ResolvedTool<'a> {
    pub target: &'a str,
    pub args: Cow<'a, Value>,
}

fn strip_key<'a>(args: &'a Value, key: &str) -> Cow<'a, Value> {
    let Some(map) = args.as_object() else {
        return Cow::Borrowed(args);
    };
    if !map.contains_key(key) {
        return Cow::Borrowed(args);
    }
    let mut cloned: Map<String, Value> = map.clone();
    cloned.remove(key);
    Cow::Owned(Value::Object(cloned))
}

fn require_discriminator<'a>(
    args: &'a Value,
    key: &str,
    allowed: &str,
) -> Result<&'a str, DomainError> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| DomainError::BadRequest(format!("{key} must be one of: {allowed}")))
}

fn normalize_propose_replan_args(args: &Value) -> Value {
    let mut map = args.as_object().cloned().unwrap_or_default();
    map.remove("action");
    let has_target = map.get("target_node_id").is_some_and(|v| !v.is_null());
    if !has_target {
        if let Some(node_id) = map.remove("node_id") {
            map.insert("target_node_id".to_string(), node_id);
        }
    }
    Value::Object(map)
}

/// Resolve a canonical MCP tool to its underlying native handler and arguments.
pub(super) fn resolve<'a>(
    tool_name: &'a str,
    args: &'a Value,
) -> Result<ResolvedTool<'a>, DomainError> {
    match tool_name {
        "claim_node" => {
            if args.get("node_id").is_some_and(|v| !v.is_null()) {
                Ok(ResolvedTool {
                    target: "claim_node",
                    args: Cow::Borrowed(args),
                })
            } else {
                if args.get("force_takeover") == Some(&Value::Bool(true)) {
                    return Err(DomainError::BadRequest(
                        "force_takeover requires node_id".into(),
                    ));
                }
                Ok(ResolvedTool {
                    target: "claim_next_node",
                    args: strip_key(args, "node_id"),
                })
            }
        }
        "manage_lease" => {
            let allowed =
                "renew, status, list, release_after_submit, request_preemption, execute_preemption";
            let target = match require_discriminator(args, "action", allowed)? {
                "release_after_submit" => "release_after_submit",
                "renew" => "renew_lease",
                "status" => "get_lease_status",
                "list" => "list_active_leases",
                "request_preemption" => "request_preemption",
                "execute_preemption" => "execute_preemption",
                _ => {
                    return Err(DomainError::BadRequest(format!(
                        "action must be one of: {allowed}"
                    )));
                }
            };
            Ok(ResolvedTool {
                target,
                args: strip_key(args, "action"),
            })
        }
        "submit_proof" => {
            let target = match args.get("mode") {
                None | Some(Value::Null) => "submit_proof",
                Some(Value::String(m)) if m == "final" => "submit_proof",
                Some(Value::String(m)) if m == "draft" => "verify_draft",
                _ => {
                    return Err(DomainError::BadRequest(
                        "mode must be one of: final, draft".into(),
                    ));
                }
            };
            Ok(ResolvedTool {
                target,
                args: strip_key(args, "mode"),
            })
        }
        "decompose_node" => {
            let allowed = "skeleton, refinement";
            let target = match require_discriminator(args, "mode", allowed)? {
                "skeleton" => "submit_skeleton",
                "refinement" => "submit_refinement",
                _ => {
                    return Err(DomainError::BadRequest(format!(
                        "mode must be one of: {allowed}"
                    )));
                }
            };
            Ok(ResolvedTool {
                target,
                args: strip_key(args, "mode"),
            })
        }
        "search_knowledge" => {
            let allowed = "lemmas";
            let target = match require_discriminator(args, "scope", allowed)? {
                "lemmas" => "search_verified_lemmas",
                retired @ ("signatures" | "imports" | "toolkit") => {
                    return Err(DomainError::BadRequest(format!(
                        "scope {retired:?} has been retired; use GET /api/v4/projects/{{project}}/knowledge"
                    )));
                }
                _ => {
                    return Err(DomainError::BadRequest(format!(
                        "scope must be one of: {allowed}"
                    )));
                }
            };
            Ok(ResolvedTool {
                target,
                args: strip_key(args, "scope"),
            })
        }
        "list_work" => {
            let allowed = "open_nodes, tasks, dispatch_queue";
            let target = match require_discriminator(args, "view", allowed)? {
                "open_nodes" => "list_open_nodes",
                "tasks" => "list_tasks",
                "dispatch_queue" => "get_dispatch_queue",
                _ => {
                    return Err(DomainError::BadRequest(format!(
                        "view must be one of: {allowed}"
                    )));
                }
            };
            Ok(ResolvedTool {
                target,
                args: strip_key(args, "view"),
            })
        }
        "inspect_task" => {
            let allowed = "summary, overview, merged, failures";
            let target = match require_discriminator(args, "view", allowed)? {
                "summary" => "get_task_summary",
                "overview" => "get_task_overview",
                "merged" => "get_merged_proof",
                "failures" => "list_failure_history",
                _ => {
                    return Err(DomainError::BadRequest(format!(
                        "view must be one of: {allowed}"
                    )));
                }
            };
            Ok(ResolvedTool {
                target,
                args: strip_key(args, "view"),
            })
        }
        "task_notes" => {
            let allowed = "list, post";
            let target = match require_discriminator(args, "action", allowed)? {
                "list" => "list_notes",
                "post" => "post_note",
                _ => {
                    return Err(DomainError::BadRequest(format!(
                        "action must be one of: {allowed}"
                    )));
                }
            };
            Ok(ResolvedTool {
                target,
                args: strip_key(args, "action"),
            })
        }
        "notices" => {
            let allowed = "list, ack";
            let target = match require_discriminator(args, "action", allowed)? {
                "list" => "list_global_notices",
                "ack" => "acknowledge_global_notice",
                _ => {
                    return Err(DomainError::BadRequest(format!(
                        "action must be one of: {allowed}"
                    )));
                }
            };
            Ok(ResolvedTool {
                target,
                args: strip_key(args, "action"),
            })
        }
        "manage_task" => {
            let allowed = "create, update_policy";
            let target = match require_discriminator(args, "action", allowed)? {
                "create" => "create_task",
                "update_policy" => "update_task_policy",
                _ => {
                    return Err(DomainError::BadRequest(format!(
                        "action must be one of: {allowed}"
                    )));
                }
            };
            Ok(ResolvedTool {
                target,
                args: strip_key(args, "action"),
            })
        }
        "update_node" => {
            let allowed = "guidance, routing, dispatch, force_release";
            let target = match require_discriminator(args, "action", allowed)? {
                "guidance" => "set_node_guidance",
                "routing" => "set_node_routing",
                "dispatch" => "set_node_dispatch",
                "force_release" => "force_release_node",
                _ => {
                    return Err(DomainError::BadRequest(format!(
                        "action must be one of: {allowed}"
                    )));
                }
            };
            Ok(ResolvedTool {
                target,
                args: strip_key(args, "action"),
            })
        }
        "replan_node" => match args.get("action") {
            None | Some(Value::Null) => Ok(ResolvedTool {
                target: "replan_node",
                args: strip_key(args, "action"),
            }),
            Some(Value::String(a)) if a == "execute" => Ok(ResolvedTool {
                target: "replan_node",
                args: strip_key(args, "action"),
            }),
            Some(Value::String(a))
                if matches!(a.as_str(), "list" | "propose")
                    && (args.get("operation_id").is_some()
                        || args.get("expected_version").is_some()) =>
            {
                Err(DomainError::BadRequest(
                    "operation_id and expected_version only apply to replan execution".into(),
                ))
            }
            Some(Value::String(a)) if a == "propose" => Ok(ResolvedTool {
                target: "propose_replan",
                args: Cow::Owned(normalize_propose_replan_args(args)),
            }),
            Some(Value::String(a)) if a == "list" => Ok(ResolvedTool {
                target: "list_replan_proposals",
                args: strip_key(args, "action"),
            }),
            _ => Err(DomainError::BadRequest(
                "action must be one of: propose, list, execute".into(),
            )),
        },
        _ => Ok(ResolvedTool {
            target: tool_name,
            args: Cow::Borrowed(args),
        }),
    }
}
