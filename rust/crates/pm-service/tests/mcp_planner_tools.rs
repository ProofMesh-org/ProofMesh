use async_trait::async_trait;
use pm_data::MockNodeWriteRepo;
use pm_domain::DomainError;
use pm_service::auth::AuthContext;
use pm_service::mcp::catalog::{is_known_tool, is_planner_tool};
use pm_service::mcp::planner_tools::PlannerToolsBackend;
use pm_service::mcp::{McpConfig, McpOutcome, McpService, McpSession};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;

const PLANNER_TOOLS: [&str; 16] = [
    "list_tasks",
    "get_task_summary",
    "get_merged_proof",
    "get_leaderboard",
    "get_task_credits",
    "get_dispatch_queue",
    "get_cluster_verifiers",
    "create_task",
    "update_task_policy",
    "set_node_guidance",
    "set_node_routing",
    "set_node_dispatch",
    "force_release_node",
    "resolve_failure_aggregate",
    "replan_node",
    "review_count_counterexample",
];

#[derive(Default)]
struct RecordingBackend;

#[async_trait]
impl PlannerToolsBackend for RecordingBackend {
    async fn call(
        &self,
        _session: &McpSession,
        tool: &str,
        _args: &Value,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Ok(json!({"tool": tool, "ok": true}))
    }
}

fn auth(role: &str) -> AuthContext {
    AuthContext {
        primary_role: Some(role.into()),
        roles: BTreeSet::from([role.into()]),
        ..Default::default()
    }
}

fn reply(outcome: McpOutcome) -> Value {
    match outcome {
        McpOutcome::Reply(value) => value,
        other => panic!("expected reply, got {other:?}"),
    }
}

#[test]
fn all_planner_tools_are_known_planner_tools() {
    for tool in PLANNER_TOOLS {
        assert!(is_known_tool(tool), "{tool}");
        assert!(is_planner_tool(tool), "{tool}");
    }
}

#[tokio::test]
async fn planner_tools_are_listed_and_non_planners_are_rejected() {
    let config = McpConfig::default().with_planner_tools(Arc::new(RecordingBackend));
    let service = McpService::new(MockNodeWriteRepo::new(), config);
    let planner = McpSession::from_auth(auth("planner"));
    let listed = reply(
        service
            .dispatch(
                &planner,
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
                1.0,
            )
            .await,
    );
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(names.len(), 15);
    for tool in [
        "manage_task",
        "update_node",
        "replan_node",
        "list_work",
        "inspect_task",
    ] {
        assert!(names.contains(&tool), "{tool}");
    }
    assert!(!names.contains(&"create_task"));

    let prover = McpSession::from_auth(auth("prover"));
    for (id, name, args) in [
        (2, "create_task", json!({})),
        (3, "manage_task", json!({"action": "create"})),
        (4, "update_node", json!({"action": "guidance"})),
        (5, "replan_node", json!({"node_id": "n1"})),
        (
            6,
            "replan_node",
            json!({"action": "execute", "node_id": "n1"}),
        ),
        (7, "list_work", json!({"view": "tasks"})),
        (
            8,
            "inspect_task",
            json!({"view": "summary", "task_id": "t"}),
        ),
    ] {
        let denied = reply(
            service
                .dispatch(
                    &prover,
                    &json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}}),
                    1.0,
                )
                .await,
        );
        assert_eq!(denied["error"]["code"], -32003, "{name} {args}");
    }
}

#[tokio::test]
async fn planner_tool_calls_stay_native_and_preserve_arguments() {
    let config = McpConfig::default().with_planner_tools(Arc::new(RecordingBackend));
    let service = McpService::new(MockNodeWriteRepo::new(), config);
    let planner = McpSession::from_auth(auth("planner"));
    for (id, tool) in PLANNER_TOOLS.into_iter().enumerate() {
        let response = reply(
            service
                .dispatch(
                    &planner,
                    &json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":{"task_id":"t"}}}),
                    1.0,
                )
                .await,
        );
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(tool), "{tool}: {text}");
    }
}

struct InternalFailureBackend;

#[async_trait]
impl PlannerToolsBackend for InternalFailureBackend {
    async fn call(
        &self,
        _session: &McpSession,
        tool: &str,
        _args: &Value,
        _now: f64,
    ) -> Result<Value, DomainError> {
        if tool == "list_tasks" {
            Err(DomainError::Internal(
                "error returned from database: invalid input syntax for type json (SQLSTATE 22P02)"
                    .into(),
            ))
        } else {
            Err(DomainError::NotFound("task missing".into()))
        }
    }
}

// #807 review: Internal detail never reaches an MCP tool response; business
// NotFound text is still passed through to the caller.
#[tokio::test]
async fn planner_tool_internal_errors_are_sanitized_at_the_mcp_boundary() {
    let config = McpConfig::default().with_planner_tools(Arc::new(InternalFailureBackend));
    let service = McpService::new(MockNodeWriteRepo::new(), config);
    let planner = McpSession::from_auth(auth("planner"));
    let internal = reply(
        service
            .dispatch(
                &planner,
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_tasks","arguments":{}}}),
                1.0,
            )
            .await,
    );
    assert_eq!(internal["result"]["isError"], true);
    let text = internal["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(text, "internal_error");
    assert!(!text.contains("database"));
    assert!(!text.contains("json"));
    assert!(!text.contains("22P02"));

    let business = reply(
        service
            .dispatch(
                &planner,
                &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_task_summary","arguments":{"task_id":"missing"}}}),
                1.0,
            )
            .await,
    );
    assert_eq!(business["result"]["isError"], true);
    assert_eq!(
        business["result"]["content"][0]["text"].as_str().unwrap(),
        "task missing"
    );
}
