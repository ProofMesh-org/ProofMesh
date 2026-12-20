//! Test the public tools/list result for the 15 canonical orthogonal MCP tools,
//! including role pruning, role-scoped enums, and strict JSON Schema compliance.
//! A single bad nested declaration can reject the entire client request.

use std::collections::{BTreeMap, BTreeSet};

use pm_data::mock::{MockNodeWriteRepo, MockProofTask};
use pm_service::{
    auth::{AuthContext, VERIFIER_ROLES},
    mcp::{
        catalog::{
            tools_for_role, CANONICAL_PLANNER_TOOLS, CANONICAL_PROVER_TOOLS, FAILURE_CLASSES,
            NOTE_KINDS,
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
        assert!(
            !schema["properties"].as_object().unwrap().is_empty(),
            "{name}: orthogonal tool must declare arguments"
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
async fn mcp_schema_audits_every_role_and_the_complete_orthogonal_catalog() {
    let svc = service();
    let catalog: BTreeSet<_> = [CANONICAL_PROVER_TOOLS, CANONICAL_PLANNER_TOOLS]
        .into_iter()
        .flatten()
        .copied()
        .collect();
    assert_eq!(catalog.len(), 15);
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
        if matches!(role, "prover" | "researcher" | "instance") {
            assert_eq!(names.len(), 13, "{role}");
            assert_eq!(
                tools["list_work"]["inputSchema"]["properties"]["view"]["enum"],
                json!(["open_nodes"])
            );
            assert_eq!(
                tools["inspect_task"]["inputSchema"]["properties"]["view"]["enum"],
                json!(["failures"])
            );
            assert_eq!(
                tools["replan_node"]["inputSchema"]["properties"]["action"]["enum"],
                json!(["propose", "list"])
            );
            assert_eq!(
                tools["replan_node"]["inputSchema"]["required"],
                json!(["action"])
            );
        } else {
            assert_eq!(names, catalog, "{role}");
            assert_eq!(
                tools["list_work"]["inputSchema"]["properties"]["view"]["enum"],
                json!(["open_nodes", "tasks", "dispatch_queue"])
            );
            assert_eq!(
                tools["inspect_task"]["inputSchema"]["properties"]["view"]["enum"],
                json!(["summary", "overview", "merged", "failures"])
            );
            assert_eq!(
                tools["replan_node"]["inputSchema"]["properties"]["action"]["enum"],
                json!(["propose", "list", "execute"])
            );
            assert_eq!(tools["replan_node"]["inputSchema"]["required"], json!([]));
            if role == "admin" {
                println!("Full orthogonal MCP catalog: {audit:?}");
            }
        }
        for absent in [
            "claim_next_node",
            "verify_draft",
            "get_task_summary",
            "set_node_dispatch",
            "publish_global_notice",
            "list_exploration",
            "reflect_route",
            "run_red_team_audit",
        ] {
            assert!(!names.contains(absent), "{role} should not list {absent}");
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
async fn mcp_issue_748_replan_and_decompose_arrays_match_child_specs() {
    for role in ["prover", "admin"] {
        let tools = listed(&service(), &session(role)).await;
        let props = &tools["replan_node"]["inputSchema"]["properties"];
        for field in ["child_specs", "keep_children", "shared_child_ids"] {
            assert_eq!(props[field]["type"], "array", "{role}.{field}");
            assert!(props[field]["items"].is_object(), "{role}.{field}");
        }
        for field in ["keep_children", "shared_child_ids"] {
            assert_eq!(props[field]["items"]["type"], "string", "{role}.{field}");
        }
        let child = &props["child_specs"]["items"];
        assert_eq!(child["type"], "object", "{role}");
        assert_eq!(child["required"], json!(["node_id", "statement"]), "{role}");
        for array in ["imports", "depends_on"] {
            assert_eq!(
                child["properties"][array]["items"]["type"], "string",
                "{role}.{array}"
            );
        }
        assert_eq!(
            child["properties"]["hypothesis_changes"]["items"]["properties"]["kind"]["type"],
            "string",
            "{role}"
        );
        let decompose_child =
            &tools["decompose_node"]["inputSchema"]["properties"]["child_specs"]["items"];
        assert_eq!(
            decompose_child["required"],
            json!(["node_id", "statement"]),
            "{role}"
        );
        for array in ["imports", "depends_on", "hypothesis_changes"] {
            assert_eq!(
                decompose_child["properties"][array]["items"]["type"], "string",
                "{role}.decompose_node.{array}"
            );
        }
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
    assert_eq!(
        tools["task_notes"]["inputSchema"]["properties"]["kind"]["enum"],
        json!(NOTE_KINDS)
    );
    assert_eq!(
        tools["task_notes"]["inputSchema"]["properties"]["limit"]["maximum"],
        200
    );
    for (action, keys) in [
        ("list", &["task_id"][..]),
        ("post", &["task_id", "content"][..]),
    ] {
        let mut args = json!({"action": action});
        for key in keys {
            let params = json!({"name":"task_notes","arguments":args});
            let result = reply(&svc, &caller, "tools/call", params).await;
            assert_eq!(result["result"]["isError"], true, "{action}.{key}");
            let text = result["result"]["content"][0]["text"].as_str().unwrap();
            assert!(
                text.contains(&format!("{key} must be a non-empty string")),
                "{text}"
            );
            args[key] = json!("test");
        }
        let params = json!({"name":"task_notes","arguments":args});
        let ok = reply(&svc, &caller, "tools/call", params).await;
        assert_eq!(ok["result"]["isError"], false, "{action}: {ok}");
    }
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
    assert_eq!(tools["claim_node"]["inputSchema"]["required"], json!([]));
    assert_eq!(
        tools["submit_proof"]["inputSchema"]["required"],
        json!(["node_id", "proof_body"])
    );
    assert_eq!(
        tools["submit_proof"]["inputSchema"]["properties"]["mode"]["enum"],
        json!(["final", "draft"])
    );
    assert_eq!(
        tools["submit_proof"]["inputSchema"]["properties"]["mode"]["default"],
        "final"
    );
    for name in [
        "save_checkpoint",
        "report_failure",
        "submit_proof",
        "decompose_node",
    ] {
        for key in ["tokens_used", "input_tokens", "output_tokens"] {
            assert_eq!(
                tools[name]["inputSchema"]["properties"][key]["maximum"],
                1_i64 << 62,
                "{name}.{key}"
            );
        }
    }
    let decompose = &tools["decompose_node"]["inputSchema"];
    assert_eq!(decompose["required"], json!(["mode", "node_id"]));
    assert_eq!(
        decompose["properties"]["hole_dependencies"]["additionalProperties"]["items"]["type"],
        "string"
    );
    let child = &decompose["properties"]["child_specs"]["items"];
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
        json!(["agent_id"])
    );
    assert_eq!(
        host["submit_proof"]["inputSchema"]["required"],
        json!(["node_id", "proof_body", "agent_id"])
    );
    assert_eq!(
        host["decompose_node"]["inputSchema"]["required"],
        json!(["mode", "node_id", "agent_id"])
    );
    assert_eq!(
        host["manage_lease"]["inputSchema"]["required"],
        json!(["action"])
    );
}

#[tokio::test]
async fn mcp_planner_bounds_notice_cursors_and_dispatch_tag_filters_match_handlers() {
    let tools = listed(&service(), &session("admin")).await;
    let schema = |name: &str| &tools[name]["inputSchema"];

    let notices = &schema("notices")["properties"];
    assert_eq!(notices["action"]["enum"], json!(["list", "ack"]));
    assert_eq!(notices["after_id"]["minimum"], 0);
    assert_eq!(notices["unread"]["type"], "boolean");
    assert_eq!(notices["notice_id"]["minimum"], 1);

    // #932: list_work preserves dispatch_queue tag filtering fields.
    let work = &schema("list_work")["properties"];
    assert_eq!(
        work["view"]["enum"],
        json!(["open_nodes", "tasks", "dispatch_queue"])
    );
    assert_eq!(work["required_tags"]["type"], "array");
    assert_eq!(work["required_tags"]["items"]["type"], "string");
    assert_eq!(work["required_tags"]["items"]["minLength"], 1);
    assert_eq!(work["limit"]["type"], "integer");
    assert_eq!(work["limit"]["minimum"], 1);
    assert_eq!(work["ready_only"]["type"], "boolean");

    let node_ctl = &schema("update_node")["properties"];
    assert_eq!(
        node_ctl["action"]["enum"],
        json!(["guidance", "routing", "dispatch", "force_release"])
    );
    assert_eq!(
        node_ctl["category"]["enum"],
        json!(pm_domain::DISPATCH_PAUSE_CATEGORIES)
    );
    assert_eq!(node_ctl["node_ids"]["minItems"], 1);
    assert_eq!(node_ctl["node_ids"]["maxItems"], 50);
    for tier in ["min_tier", "preferred_tier"] {
        assert_eq!(node_ctl[tier]["enum"], json!(["S", "A", "B", "C", ""]));
    }
    assert_eq!(
        node_ctl["difficulty"]["enum"],
        json!(pm_domain::NODE_DIFFICULTIES)
    );

    let task_ctl = &schema("manage_task")["properties"];
    assert_eq!(
        task_ctl["action"]["enum"],
        json!(["create", "update_policy"])
    );
    assert_eq!(task_ctl["priority"]["minimum"], 1);
    assert_eq!(task_ctl["priority"]["maximum"], 100);
    assert_eq!(task_ctl["co_planners"]["maxItems"], 32);
}

// Pin the exact required arguments of every canonical orthogonal tool.
// No catch-all default: additions must be checked against their actual handler.
#[tokio::test]
async fn mcp_required_arguments_cover_all_15_canonical_tools() {
    let tools = listed(&service(), &session("admin")).await;
    assert_eq!(tools.len(), 15);
    for (name, tool) in tools {
        let required: &[&str] = match name.as_str() {
            "claim_node" | "replan_node" => &[],
            "manage_lease" | "notices" | "manage_task" | "update_node" => &["action"],
            "submit_proof" => &["node_id", "proof_body"],
            "get_verification_job" => &["job_id"],
            "decompose_node" => &["mode", "node_id"],
            "save_checkpoint" => &["node_id"],
            "report_failure" => &["node_id", "failure_class"],
            "search_knowledge" => &["scope"],
            "list_work" => &["view"],
            "inspect_task" => &["view", "task_id"],
            "task_notes" => &["action", "task_id"],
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
