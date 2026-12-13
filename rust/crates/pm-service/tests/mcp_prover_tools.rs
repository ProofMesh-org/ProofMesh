use pm_data::MockNodeWriteRepo;
use pm_service::{
    auth::{AuthContext, StaticTokenConfig},
    live::tiers::TierConfig,
    mcp::{McpConfig, McpOutcome, McpService, McpSession},
    LiveService,
};
use serde_json::{json, Value};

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

async fn model_tiers(
    service: &McpService<MockNodeWriteRepo>,
    prover: &McpSession,
    args: Value,
) -> Result<Value, String> {
    let request = json!({
        "jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"get_model_tiers","arguments":args}
    });
    let response = reply(service.dispatch(prover, &request, 10.0).await);
    let result = &response["result"];
    let text = result["content"][0]["text"].as_str().unwrap();
    if result["isError"] == true {
        return Err(text.to_owned());
    }
    Ok(serde_json::from_str(text).unwrap())
}

#[tokio::test]
async fn model_tiers_match_http_for_global_and_member_overrides() {
    let tiers = TierConfig {
        tier_overrides: vec![
            ("lab-model".into(), "S".into()),
            ("lab-*".into(), "B".into()),
            ("example-secret".into(), "C".into()),
        ],
        member_tier_overrides: [(
            "ada".into(),
            vec![
                ("lab-model".into(), "A".into()),
                ("ada-only".into(), "C".into()),
            ],
        )]
        .into(),
    };
    let tokens = StaticTokenConfig {
        host_token: Some("example-secret".into()),
        ..Default::default()
    };
    let live = LiveService::new((), (), &tokens, tiers);
    let config = McpConfig {
        model_tiers: live.model_tier_catalog(),
        ..Default::default()
    };
    let service = McpService::new(MockNodeWriteRepo::new(), config);
    for (member, tier, rank) in [("grace", "S", 4), ("ada", "A", 3)] {
        let prover = session(member, "prover");
        let id = "openai/lab-model-high";
        let args = json!({"model_id":id});
        let payload = model_tiers(&service, &prover, args).await.unwrap();
        let class = &payload["classification"];
        assert_eq!(class["tier"], tier);
        assert_eq!(class["rank"], rank);
        assert_eq!(class["matched_by"], "override");
        assert_eq!(
            payload,
            live.model_tiers_for(&prover.auth, Some(id)).unwrap()
        );

        let catalog = model_tiers(&service, &prover, json!({})).await.unwrap();
        assert_eq!(catalog, live.model_tiers(&prover.auth).unwrap());
        assert!(catalog["tiers"][tier]["models"]
            .as_array()
            .unwrap()
            .contains(&json!("lab-model")));
        assert_eq!(catalog.to_string().contains("ada-only"), member == "ada");
        assert!(!catalog.to_string().contains("example-secret"));
    }

    let mut instance = session("grace", "prover");
    instance.auth.instance_enabled = Some(true);
    instance.auth.agent_id = Some("ada".into());
    let query = |id: &str| json!({"model_id":id});
    let other = model_tiers(&service, &instance, query("ada-only"))
        .await
        .unwrap();
    assert_eq!(other["classification"]["matched_by"], "unknown");
    let glob = model_tiers(&service, &instance, query("lab-other"))
        .await
        .unwrap();
    assert_eq!(glob["classification"]["tier"], "B");
    assert!(model_tiers(&service, &instance, query("example-secret"))
        .await
        .is_err());
}

#[tokio::test]
async fn model_tiers_keep_defaults_and_validate_explicit_model_ids() {
    let service = McpService::new(MockNodeWriteRepo::new(), McpConfig::default());
    let prover = session("ada", "prover");
    let catalog = model_tiers(&service, &prover, json!({})).await.unwrap();
    assert!(catalog.get("classification").is_none());
    for (id, tier, source) in [
        ("gpt-6.2-astra", "S", "catalog"),
        ("lab-model", "U", "unknown"),
    ] {
        let payload = model_tiers(&service, &prover, json!({"model_id":id}))
            .await
            .unwrap();
        assert_eq!(payload["classification"]["tier"], tier);
        assert_eq!(payload["classification"]["matched_by"], source);
    }
    for invalid in [Value::Null, json!(42), json!("")] {
        assert!(model_tiers(&service, &prover, json!({"model_id":invalid}))
            .await
            .is_err());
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
