use pm_data::MockNodeWriteRepo;
use pm_service::{
    auth::AuthContext,
    mcp::{McpConfig, McpOutcome, McpService, McpSession},
};
use serde_json::json;

fn session(member: &str, role: &str) -> McpSession {
    McpSession::from_auth(AuthContext {
        member_id: Some(member.into()),
        roles: [role.to_string()].into(),
        primary_role: Some(role.into()),
        ..Default::default()
    })
}

fn reply(outcome: McpOutcome) -> serde_json::Value {
    match outcome {
        McpOutcome::Reply(value) => value,
        other => panic!("expected reply, got {other:?}"),
    }
}

#[tokio::test]
async fn prover_tool_catalog_has_native_metadata_and_role_boundaries() {
    let service = McpService::new(MockNodeWriteRepo::new(), McpConfig::default());
    let prover = session("ada", "prover");
    let list = reply(
        service
            .dispatch(
                &prover,
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
                10.0,
            )
            .await,
    );
    let tools = list["result"]["tools"].as_array().unwrap();
    for name in [
        "get_decomposition_guide",
        "get_model_tiers",
        "list_failure_history",
        "list_global_notices",
        "acknowledge_global_notice",
        "propose_replan",
        "list_replan_proposals",
    ] {
        let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
        assert_eq!(tool["inputSchema"]["type"], "object");
    }
    assert!(tools
        .iter()
        .all(|tool| tool["name"] != "publish_global_notice"));

    let admin = session("root", "admin");
    let denied = reply(service.dispatch(&prover, &json!({
        "jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"publish_global_notice","arguments":{"request_key":"x","body":"y"}}
    }), 10.0).await);
    assert_eq!(denied["error"]["code"], -32003);
    let _ = admin;
}

#[tokio::test]
async fn native_static_tools_validate_arguments_without_python_fallback() {
    let service = McpService::new(MockNodeWriteRepo::new(), McpConfig::default());
    let prover = session("ada", "prover");
    let guide = reply(
        service
            .dispatch(
                &prover,
                &json!({
                    "jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"get_decomposition_guide","arguments":{}}
                }),
                10.0,
            )
            .await,
    );
    assert_eq!(guide["result"]["isError"], false);
    let bad = reply(
        service
            .dispatch(
                &prover,
                &json!({
                    "jsonrpc":"2.0","id":2,"method":"tools/call",
                    "params":{"name":"list_failure_history","arguments":{"limit":0}}
                }),
                10.0,
            )
            .await,
    );
    assert_eq!(bad["result"]["isError"], true);
}
