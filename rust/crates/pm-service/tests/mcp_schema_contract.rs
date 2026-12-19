//! Test the public tools/list result, including role pruning and deployment
//! policy. A single bad nested declaration can reject the entire client request.

use std::collections::{BTreeMap, BTreeSet};

use pm_data::mock::{MockNodeWriteRepo, MockProofTask};
use pm_service::{
    auth::{AuthContext, VERIFIER_ROLES},
    mcp::{
        catalog::{
            tools_for_role, ADMIN_TOOLS, FAILURE_CLASSES, NOTE_KINDS, PLANNER_TOOLS, PROVER_TOOLS,
        },
        McpConfig, McpOutcome, McpService, McpSession,
    },
};
use serde_json::{json, Value};

type Service = McpService<MockNodeWriteRepo>;
type Catalog = BTreeMap<String, Value>;

fn service() -> Service {
    McpService::new(MockNodeWriteRepo::new(), McpConfig::default())
}

fn session(role: &str) -> McpSession {
    McpSession::from_auth(AuthContext {
        member_id: Some("ada".into()),
        primary_role: Some(role.into()),
        roles: [role.into()].into(),
        ..Default::default()
    })
}

async fn reply(svc: &Service, caller: &McpSession, method: &str, params: Value) -> Value {
    let message = json!({"jsonrpc":"2.0","id":"schema","method":method,"params":params});
    let McpOutcome::Reply(reply) = svc.dispatch(caller, &message, 100.).await else {
        panic!("expected a JSON-RPC reply for {method}");
    };
    assert_eq!(reply["id"], "schema");
    reply
}

async fn listed(svc: &Service, caller: &McpSession) -> Catalog {
    let mut reply = reply(svc, caller, "tools/list", json!({})).await;
    let tools = reply["result"]["tools"].as_array_mut().expect("tools/list");
    let mut catalog = Catalog::new();
    for tool in tools.drain(..) {
        let name = tool["name"].as_str().expect("tool name").to_owned();
        assert!(
            catalog.insert(name.clone(), tool).is_none(),
            "duplicate {name}"
        );
    }
    catalog
}

fn matches_type(ty: &str, value: &Value) -> bool {
    match ty {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        _ => false,
    }
}

#[derive(Default, Debug)]
struct Audit {
    tools: usize,
    properties: usize,
    arrays: usize,
    required: usize,
}

impl Audit {
    fn tool(&mut self, name: &str, tool: &Value) {
        self.tools += 1;
        assert!(
            tool["description"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty()),
            "{name}: missing description"
        );
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object", "{name}");
        assert!(schema["required"].is_array(), "{name}: required");
        let zero_args = matches!(
            name,
            "get_decomposition_guide" | "get_leaderboard" | "get_cluster_verifiers"
        );
        assert_eq!(
            schema["properties"].as_object().unwrap().is_empty(),
            zero_args,
            "{name}: unexpected argument contract"
        );
        self.node(name, schema);
    }

    fn node(&mut self, path: &str, node: &Value) {
        let object = node
            .as_object()
            .unwrap_or_else(|| panic!("{path}: expected a schema object"));
        let ty = node["type"]
            .as_str()
            .unwrap_or_else(|| panic!("{path}: need a single type"));
        // Restrict the schema language so a new container cannot bypass this walk.
        for key in object.keys() {
            let valid = match key.as_str() {
                "type" | "description" | "default" | "enum" => true,
                "properties"
                | "required"
                | "additionalProperties"
                | "minProperties"
                | "maxProperties" => ty == "object",
                "items" | "minItems" | "maxItems" => ty == "array",
                "minimum" | "maximum" => matches!(ty, "integer" | "number"),
                "minLength" | "maxLength" | "pattern" => ty == "string",
                _ => false,
            };
            assert!(valid, "{path}: unexpected {key} on {ty}");
        }
        match ty {
            "array" => {
                self.arrays += 1;
                assert!(
                    node["items"].is_object(),
                    "{path}: missing or invalid items"
                );
                self.node(&format!("{path}.items"), &node["items"]);
            }
            "object" => {
                let props = node["properties"]
                    .as_object()
                    .unwrap_or_else(|| panic!("{path}: properties"));
                assert!(
                    !path.contains('.') || !props.is_empty(),
                    "{path}: empty nested object"
                );
                if let Some(keys) = node.get("required") {
                    let mut seen = BTreeSet::new();
                    for key in keys
                        .as_array()
                        .unwrap_or_else(|| panic!("{path}: required must be a list"))
                    {
                        let key = key
                            .as_str()
                            .unwrap_or_else(|| panic!("{path}: non-string required"));
                        assert!(seen.insert(key), "{path}: duplicate required {key}");
                        assert!(props.contains_key(key), "{path}: undeclared required {key}");
                        self.required += 1;
                    }
                }
                for (name, property) in props {
                    self.properties += 1;
                    self.node(&format!("{path}.{name}"), property);
                }
                if let Some(extra) = node.get("additionalProperties") {
                    self.node(&format!("{path}.additionalProperties"), extra);
                }
            }
            "string" | "boolean" | "integer" | "number" => {}
            _ => panic!("{path}: invalid type {ty}"),
        }
        if let Some(default) = node.get("default") {
            assert!(
                matches_type(ty, default),
                "{path}: invalid default {default}"
            );
        }
        if let Some(values) = node.get("enum") {
            let values = values
                .as_array()
                .unwrap_or_else(|| panic!("{path}: invalid enum"));
            assert!(!values.is_empty(), "{path}: empty enum");
            for (index, value) in values.iter().enumerate() {
                assert!(
                    matches_type(ty, value),
                    "{path}: {value} disagrees with {ty}"
                );
                assert!(
                    !values[..index].contains(value),
                    "{path}: duplicate {value}"
                );
            }
            if let Some(default) = node.get("default") {
                assert!(
                    values.contains(default),
                    "{path}: default {default} outside enum"
                );
            }
        }
    }
}

#[tokio::test]
async fn mcp_schema_audits_every_role_and_the_complete_catalog() {
    let svc = service();
    let catalog: BTreeSet<_> = [PROVER_TOOLS, PLANNER_TOOLS, ADMIN_TOOLS]
        .into_iter()
        .flatten()
        .copied()
        .collect();
    assert_eq!(catalog.len(), 47);
    let mut seen = BTreeSet::new();
    for role in [
        "prover",
        "researcher",
        "planner",
        "admin",
        "instance",
        "host",
    ] {
        let mut caller = session(role);
        match role {
            "instance" => {
                caller = session("prover");
                caller.auth.instance_enabled = Some(true);
                caller.auth.agent_id = Some("ada:1".into());
            }
            "host" => {
                caller = session("planner");
                caller.auth.member_id = None;
            }
            _ => {}
        }
        let tools = listed(&svc, &caller).await;
        let names: BTreeSet<_> = tools.keys().map(String::as_str).collect();
        let expected: BTreeSet<_> = tools_for_role(caller.discovery_role(), false, true)
            .into_iter()
            .collect();
        assert_eq!(names, expected, "{role}");
        let mut audit = Audit::default();
        for (name, tool) in &tools {
            audit.tool(name, tool);
            seen.insert(name.clone());
        }
        if role == "admin" {
            assert_eq!(names, catalog);
            println!("Full MCP catalog: {audit:?}");
        }
    }
    assert_eq!(
        seen.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        catalog
    );
    for role in VERIFIER_ROLES {
        let result = reply(&svc, &session(role), "tools/list", json!({})).await;
        assert_eq!(result["error"]["code"], -32003, "{role}");
        assert!(
            result.get("result").is_none(),
            "{role} must not see a catalog"
        );
    }
}

#[tokio::test]
async fn mcp_issue_748_replan_arrays_match_child_specs_and_overview_ids() {
    let tools = listed(&service(), &session("admin")).await;
    let props = &tools["propose_replan"]["inputSchema"]["properties"];
    for field in ["child_specs", "keep_children", "shared_child_ids"] {
        assert_eq!(props[field]["type"], "array", "{field}");
        assert!(props[field]["items"].is_object(), "{field}");
    }
    for field in ["keep_children", "shared_child_ids"] {
        assert_eq!(props[field]["items"]["type"], "string");
    }
    let child = &props["child_specs"]["items"];
    assert_eq!(child["type"], "object");
    assert_eq!(child["required"], json!(["node_id", "statement"]));
    for name in ["propose_replan", "replan_node"] {
        let child = &tools[name]["inputSchema"]["properties"]["child_specs"]["items"];
        assert_eq!(child["required"], json!(["node_id", "statement"]), "{name}");
        for array in ["imports", "depends_on"] {
            assert_eq!(
                child["properties"][array]["items"]["type"], "string",
                "{name}.{array}"
            );
        }
        assert_eq!(
            child["properties"]["hypothesis_changes"]["items"]["properties"]["kind"]["type"],
            "string",
            "{name}"
        );
    }
    let refinement_child =
        &tools["submit_refinement"]["inputSchema"]["properties"]["child_specs"]["items"];
    assert_eq!(
        refinement_child["required"],
        json!(["node_id", "statement"])
    );
    for array in ["imports", "depends_on", "hypothesis_changes"] {
        assert_eq!(
            refinement_child["properties"][array]["items"]["type"], "string",
            "submit_refinement.{array}"
        );
    }
}

#[tokio::test]
async fn mcp_client_39_required_strings_match_native_call_errors() {
    let repo = MockNodeWriteRepo::new();
    repo.seed(|state| {
        state.tasks.insert(
            "test".into(),
            MockProofTask {
                task_id: "test".into(),
                ..Default::default()
            },
        );
    });
    let svc = McpService::new(repo, McpConfig::default());
    let caller = session("prover");
    let tools = listed(&svc, &caller).await;
    for (name, keys) in [
        ("report_presence", &["model_id", "harness"][..]),
        ("post_note", &["task_id", "content"][..]),
        ("list_notes", &["task_id"][..]),
    ] {
        let schema = &tools[name]["inputSchema"];
        assert_eq!(schema["required"], json!(keys), "{name}");
        let mut args = json!({});
        for key in keys {
            assert_eq!(schema["properties"][key]["type"], "string");
            assert_eq!(schema["properties"][key]["minLength"], 1);
            let params = json!({"name":name,"arguments":args});
            let result = reply(&svc, &caller, "tools/call", params).await;
            assert_eq!(result["result"]["isError"], true, "{name}.{key}");
            let text = result["result"]["content"][0]["text"].as_str().unwrap();
            assert!(
                text.contains(&format!("{key} must be a non-empty string")),
                "{text}"
            );
            args[key] = json!("test");
        }
        let params = json!({"name":name,"arguments":args});
        let ok = reply(&svc, &caller, "tools/call", params).await;
        assert_eq!(ok["result"]["isError"], false, "{name}: {ok}");
    }
    assert_eq!(
        tools["post_note"]["inputSchema"]["properties"]["kind"]["enum"],
        json!(NOTE_KINDS)
    );
    assert_eq!(
        tools["list_notes"]["inputSchema"]["properties"]["limit"]["maximum"],
        200
    );
}

#[tokio::test]
async fn mcp_submission_contracts_follow_routing_and_lease_identity() {
    let svc = service();
    let member = session("prover");
    let tools = listed(&svc, &member).await;
    assert_eq!(
        tools["report_failure"]["inputSchema"]["properties"]["failure_class"]["enum"],
        json!(FAILURE_CLASSES)
    );
    assert_eq!(
        tools["claim_node"]["inputSchema"]["required"],
        json!(["node_id"])
    );
    assert_eq!(
        tools["verify_draft"]["inputSchema"]["required"],
        json!(["node_id", "proof_body"])
    );
    for key in ["tokens_used", "input_tokens", "output_tokens"] {
        assert!(tools["verify_draft"]["inputSchema"]["properties"]
            .get(key)
            .is_none());
        assert_eq!(
            tools["submit_proof"]["inputSchema"]["properties"][key]["maximum"],
            1_i64 << 62
        );
    }
    let skeleton = &tools["submit_skeleton"]["inputSchema"];
    assert_eq!(
        skeleton["required"],
        json!(["node_id", "skeleton_proof", "lease_epoch", "submission_id"])
    );
    assert_eq!(
        skeleton["properties"]["hole_dependencies"]["additionalProperties"]["items"]["type"],
        "string"
    );
    let mut audit = Audit::default();
    for (name, tool) in &tools {
        audit.tool(name, tool);
    }
    let child = &tools["submit_refinement"]["inputSchema"]["properties"]["child_specs"]["items"];
    assert_eq!(
        child["properties"]["min_tier"]["enum"],
        json!(pm_domain::MODEL_TIERS)
    );
    assert_eq!(
        child["properties"]["hypothesis_changes"]["items"]["type"],
        "string"
    );
    let host = listed(&svc, &McpSession::default()).await;
    assert_eq!(
        host["claim_node"]["inputSchema"]["required"],
        json!(["node_id", "agent_id"])
    );
    assert_eq!(
        host["submit_skeleton"]["inputSchema"]["required"],
        json!([
            "node_id",
            "skeleton_proof",
            "lease_epoch",
            "submission_id",
            "agent_id"
        ])
    );
    assert_eq!(
        host["list_active_leases"]["inputSchema"]["required"],
        json!(["member_id"])
    );
}

#[tokio::test]
async fn mcp_planner_bounds_notice_cursors_and_dispatch_wire_types_match_handlers() {
    let tools = listed(&service(), &session("admin")).await;
    let schema = |name: &str| &tools[name]["inputSchema"];
    let notices = &schema("list_global_notices")["properties"];
    assert_eq!(notices["after_id"]["minimum"], 0);
    assert_eq!(notices["unread"]["type"], "boolean");
    for name in ["acknowledge_global_notice", "revoke_global_notice"] {
        assert_eq!(schema(name)["required"], json!(["notice_id"]));
    }
    let queue = &schema("get_dispatch_queue")["properties"];
    assert_eq!(queue["required_tags"]["type"], "array");
    assert_eq!(queue["required_tags"]["items"]["type"], "string");
    assert_eq!(queue["required_tags"]["items"]["minLength"], 1);
    assert_eq!(queue["limit"]["type"], "string");
    assert_eq!(queue["ready_only"]["type"], "string");
    assert_eq!(queue["ready_only"]["enum"], json!(["true", "false"]));
    let dispatch = schema("set_node_dispatch");
    assert_eq!(dispatch["required"], json!(["node_ids", "paused"]));
    assert_eq!(
        dispatch["properties"]["category"]["enum"],
        json!(pm_domain::DISPATCH_PAUSE_CATEGORIES)
    );
    let ids = &dispatch["properties"]["node_ids"];
    assert_eq!(ids["minItems"], 1);
    assert_eq!(ids["maxItems"], 50);
    let routing = &schema("set_node_routing")["properties"];
    for tier in ["min_tier", "preferred_tier"] {
        assert_eq!(routing[tier]["enum"], json!(["S", "A", "B", "C", ""]));
    }
    assert_eq!(
        routing["difficulty"]["enum"],
        json!(pm_domain::NODE_DIFFICULTIES)
    );
    for name in ["create_task", "update_task_policy"] {
        let props = &schema(name)["properties"];
        assert_eq!(props["priority"]["minimum"], 1);
        assert_eq!(props["priority"]["maximum"], 100);
        assert_eq!(props["co_planners"]["maxItems"], 32);
    }
}

// A structurally valid schema can still omit a mandatory parameter (#39).
// Pin the expected signature of each tool for a named member.
// No catch-all default: additions must be checked against their actual handler.
#[tokio::test]
async fn mcp_required_arguments_cover_the_full_default_catalog() {
    let tools = listed(&service(), &session("admin")).await;
    for (name, tool) in tools {
        let required: &[&str] = match name.as_str() {
            "get_decomposition_guide"
            | "get_leaderboard"
            | "get_cluster_verifiers"
            | "claim_next_node"
            | "list_active_leases"
            | "list_tasks"
            | "list_global_notices"
            | "get_model_tiers"
            | "get_dispatch_queue" => &[],
            "report_presence" => &["model_id", "harness"],
            "post_note" => &["task_id", "content"],
            "list_notes"
            | "list_failure_history"
            | "list_open_nodes"
            | "list_replan_proposals"
            | "get_allowed_import_signatures"
            | "update_task_policy"
            | "get_task_summary"
            | "get_task_overview"
            | "get_merged_proof"
            | "get_task_credits" => &["task_id"],
            "search_task_imports" => &["task_id", "query"],
            "search_toolkit_catalog" | "search_verified_lemmas" => &["query"],
            "claim_node" | "renew_lease" | "get_lease_status" | "save_checkpoint"
            | "replan_node" | "force_release_node" | "set_node_guidance" | "set_node_routing" => {
                &["node_id"]
            }
            "propose_replan" => &["target_node_id", "glue_proof", "rationale"],
            "review_replan_proposal" => &["proposal_id", "decision"],
            "verify_draft" | "submit_proof" => &["node_id", "proof_body"],
            "get_verification_job" => &["job_id"],
            "submit_skeleton" => &["node_id", "skeleton_proof", "lease_epoch", "submission_id"],
            "submit_refinement" => &["node_id", "glue_proof", "child_specs"],
            "report_failure" => &["node_id", "failure_class"],
            "acknowledge_global_notice" | "revoke_global_notice" => &["notice_id"],
            "publish_global_notice" => &["request_key", "body"],
            "set_node_dispatch" => &["node_ids", "paused"],
            "resolve_failure_aggregate" => &["aggregate_id"],
            "create_task" => &["module_name", "frozen_statement"],
            "review_count_counterexample" => &["node_id", "failure_id", "decision", "review_note"],
            _ => panic!("review required arguments for {name}"),
        };
        let actual: BTreeSet<_> = tool["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|key| key.as_str().unwrap())
            .collect();
        assert_eq!(actual, required.iter().copied().collect(), "{name}");
    }
}
