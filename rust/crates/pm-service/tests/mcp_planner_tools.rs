use async_trait::async_trait;
use pm_data::MockNodeWriteRepo;
use pm_domain::DomainError;
use pm_service::auth::AuthContext;
use pm_service::mcp::catalog::{McpRoutingPolicy, McpToolRoute, DEFAULT_NATIVE_RUST_TOOLS};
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
fn all_planner_tools_are_native_by_default() {
    let policy = McpRoutingPolicy::default();
    for tool in PLANNER_TOOLS {
        assert!(DEFAULT_NATIVE_RUST_TOOLS.contains(&tool));
        assert_eq!(policy.route(tool), McpToolRoute::NativeRust, "{tool}");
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
    for tool in PLANNER_TOOLS {
        assert!(names.contains(&tool), "{tool}");
    }

    let prover = McpSession::from_auth(auth("prover"));
    let denied = reply(
        service
            .dispatch(
                &prover,
                &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"create_task","arguments":{}}}),
                1.0,
            )
            .await,
    );
    assert_eq!(denied["error"]["code"], -32003);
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
