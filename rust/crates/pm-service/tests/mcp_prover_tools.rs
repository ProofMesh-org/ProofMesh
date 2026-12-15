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
async fn model_tiers_drive_both_native_claim_paths_for_the_authenticated_member() {
    use pm_data::mock::{MockProofNode, MockProofTask};

    let model = "gpt-6.3-astra";
    let tiers = TierConfig {
        tier_overrides: vec![(model.into(), "A".into())],
        member_tier_overrides: [("ada".into(), vec![(model.into(), "S".into())])].into(),
    };
    let live = LiveService::new((), (), &StaticTokenConfig::default(), tiers);
    let repo = MockNodeWriteRepo::new();
    repo.seed(|state| {
        state.tasks.insert(
            "toy".into(),
            MockProofTask {
                task_id: "toy".into(),
                ..Default::default()
            },
        );
        for id in ["first", "second"] {
            state.nodes.insert(
                id.into(),
                MockProofNode {
                    node_id: id.into(),
                    task_id: "toy".into(),
                    min_tier: Some("S".into()),
                    ..Default::default()
                },
            );
        }
    });
    let service = McpService::new(
        repo,
        McpConfig {
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        },
    );
    let call = |member: &str, name: &str, arguments: Value| {
        let mut prover = session(member, "prover");
        prover.auth.agent_id = Some(format!("{member}:slot"));
        prover.auth.instance_enabled = Some(true);
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                            "params":{"name":name,"arguments":arguments}});
        let service = &service;
        async move { reply(service.dispatch(&prover, &request, 10.).await)["result"].clone() }
    };
    let payload = |result: &Value| -> Value {
        assert_eq!(result["isError"], false, "{result}");
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    for id in [model, "unlisted-unknown"] {
        let next = call("bo", "claim_next_node", json!({"model_id":id})).await;
        assert_eq!(payload(&next)["dispatched"], false);
        let manual = call("bo", "claim_node", json!({"model_id":id,"node_id":"first"})).await;
        assert_eq!(manual["isError"], true);
        assert!(manual["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("minimum tier"));
    }
    let first = call(
        "ada",
        "claim_node",
        json!({"model_id":model,"node_id":"first"}),
    )
    .await;
    assert_eq!(payload(&first)["node_id"], "first");
    let next = call("ada", "claim_next_node", json!({"model_id":model})).await;
    assert_eq!(payload(&next)["node_id"], "second");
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
    let schema = &tools
        .iter()
        .find(|t| t["name"] == "list_failure_history")
        .unwrap()["inputSchema"];
    assert_eq!(schema["required"], json!(["task_id"]));
    assert_eq!(
        schema["properties"]["limit"],
        json!({"type":"integer","minimum":1,"maximum":50,"default":20})
    );
    for key in ["version", "before_id"] {
        assert_eq!(
            schema["properties"][key],
            json!({"type":"integer","minimum":1,"maximum":i64::MAX})
        );
    }
    assert_eq!(
        schema["properties"]["strategy_fingerprint"]["maxLength"],
        96
    );
    assert_eq!(schema["properties"]["node_id"]["maxLength"], 128);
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

fn assert_array_schemas_declare_items(value: &Value, path: &str) {
    match value {
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("array") {
                assert!(
                    map.get("items").is_some_and(Value::is_object),
                    "{path}: array schema lacks an object items declaration"
                );
            }
            for (key, child) in map {
                assert_array_schemas_declare_items(child, &format!("{path}.{key}"));
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                assert_array_schemas_declare_items(item, &format!("{path}[{index}]"));
            }
        }
        _ => {}
    }
}

async fn listed_tool_schema(
    service: &McpService<MockNodeWriteRepo>,
    session: &McpSession,
    name: &str,
) -> Value {
    let list = reply(
        service
            .dispatch(
                session,
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
                10.0,
            )
            .await,
    );
    list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("tool {name} is not listed for this role"))["inputSchema"]
        .clone()
}

#[tokio::test]
async fn every_role_tool_schema_declares_array_items() {
    let service = McpService::new(MockNodeWriteRepo::new(), McpConfig::default());
    for role in ["prover", "planner", "admin"] {
        let session = session("ada", role);
        let list = reply(
            service
                .dispatch(
                    &session,
                    &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
                    10.0,
                )
                .await,
        );
        let tools = list["result"]["tools"].as_array().unwrap();
        assert!(!tools.is_empty(), "{role}: tools/list is empty");
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            assert_eq!(tool["inputSchema"]["type"], "object", "{name}: schema type");
            assert_array_schemas_declare_items(&tool["inputSchema"], name);
        }
    }
}

#[tokio::test]
async fn replan_schemas_declare_upstream_child_spec_items() {
    let service = McpService::new(MockNodeWriteRepo::new(), McpConfig::default());
    let propose = listed_tool_schema(&service, &session("ada", "prover"), "propose_replan").await;
    let replan = listed_tool_schema(&service, &session("root", "planner"), "replan_node").await;

    let child = &propose["properties"]["child_specs"]["items"];
    assert_eq!(child["type"], "object");
    assert_eq!(child["required"], json!(["node_id", "statement"]));
    assert_eq!(child["additionalProperties"], json!(false));
    for key in [
        "node_id",
        "statement",
        "difficulty",
        "min_tier",
        "preferred_tier",
        "imports",
        "depends_on",
        "hypothesis_changes",
    ] {
        assert!(
            child["properties"].get(key).is_some(),
            "child spec schema missing {key}"
        );
    }
    assert!(child["properties"].get("planner_guidance").is_none());
    assert_eq!(
        child["properties"]["difficulty"]["enum"],
        json!(["hard", "normal", "chore"])
    );
    assert_eq!(
        child["properties"]["min_tier"]["enum"],
        json!(["S", "A", "B", "C"])
    );
    let changes = &child["properties"]["hypothesis_changes"];
    assert_eq!(changes["maxItems"], json!(8));
    assert_eq!(changes["items"]["required"], json!(["kind"]));
    assert_eq!(
        changes["items"]["properties"]["kind"]["enum"],
        json!(["added", "removed", "weakened"])
    );

    let keep_children = json!({
        "type": "array",
        "items": {"type": "string"},
        "maxItems": 8,
        "uniqueItems": true
    });
    assert_eq!(propose["properties"]["keep_children"], keep_children);
    assert_eq!(replan["properties"]["keep_children"], keep_children);
    assert_eq!(propose["properties"]["child_specs"]["maxItems"], json!(8));
    let shared_items = &propose["properties"]["shared_child_ids"]["items"]["anyOf"];
    assert_eq!(shared_items.as_array().unwrap().len(), 2);
    assert_eq!(shared_items[0], json!({"type": "string"}));
    assert_eq!(shared_items[1]["required"], json!(["node_id", "version"]));

    let planner_child = &replan["properties"]["child_specs"]["items"];
    assert_eq!(planner_child["required"], json!(["node_id", "statement"]));
    for key in [
        "planner_guidance",
        "dispatch_paused",
        "pause_category",
        "pause_reason",
    ] {
        assert!(
            planner_child["properties"].get(key).is_some(),
            "planner child spec schema missing {key}"
        );
    }
    assert_eq!(
        planner_child["properties"]["planner_guidance"]["maxLength"],
        json!(4096)
    );
    assert_eq!(replan["properties"]["child_specs"]["maxItems"], json!(8));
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
                    "params":{"name":"list_failure_history","arguments":{"task_id":"t","limit":0}}
                }),
                10.0,
            )
            .await,
    );
    assert_eq!(bad["result"]["isError"], true);
}

#[cfg(test)]
mod failure_history {
    use super::{reply, session, McpConfig, McpService, MockNodeWriteRepo};
    use pm_data::mock::{MockProofNode, MockProofTask};
    use pm_domain::{
        OverviewNegativeCacheRecord, PublicVerificationJobRecord, ReportFailureRequest,
    };
    use serde_json::{json, Value};

    async fn history(service: &McpService<MockNodeWriteRepo>, role: &str, args: Value) -> Value {
        reply(
            service
                .dispatch(
                    &session("ada", role),
                    &json!({
                        "jsonrpc":"2.0", "id":1, "method":"tools/call",
                        "params":{"name":"list_failure_history", "arguments":args},
                    }),
                    10.0,
                )
                .await,
        )
    }

    fn payload(reply: Value) -> Value {
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    fn history_repo() -> MockNodeWriteRepo {
        let repo = MockNodeWriteRepo::new();
        repo.seed(|s| {
            for task in ["t", "other"] {
                s.tasks.insert(
                    task.into(),
                    MockProofTask {
                        task_id: task.into(),
                        ..Default::default()
                    },
                );
            }
            for (node, task, status) in [
                ("A", "t", "OPEN"),
                ("B", "t", "PRUNED"),
                ("C", "other", "OPEN"),
            ] {
                s.nodes.insert(
                    node.into(),
                    MockProofNode {
                        node_id: node.into(),
                        task_id: task.into(),
                        status: status.into(),
                        version: 2,
                        ..Default::default()
                    },
                );
            }
            for (id, node, version) in [
                (1, "A", 1),
                (2, "A", 2),
                (3, "B", 1),
                (4, "C", 2),
                (5, "A", 2),
            ] {
                s.failures.push((
                    id,
                    ReportFailureRequest {
                        node_id: node.into(),
                        expected_version: Some(version),
                        failure_class: "LOCAL_STUCK".into(),
                        ..Default::default()
                    },
                ));
                s.negative_cache_entries.push(OverviewNegativeCacheRecord {
                    id,
                    node_id: node.into(),
                    version,
                    failure_class: "LOCAL_STUCK".into(),
                    strategy_fingerprint: "a%_b".into(),
                    compiler_fact: "observation\u{202e}".into(),
                    tried_approach: format!(
                        "{} vj_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "😀".repeat(241)
                    ),
                    lean_error_digest: "vj_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
                    count_counterexample: Some(
                        json!({"instance":"toy", "disposition":"CONFIRMED"}).to_string(),
                    ),
                    ..Default::default()
                });
            }
        });
        repo
    }

    #[tokio::test]
    async fn failure_history_keeps_repeated_strategies_and_old_and_pruned_rows() {
        let service = McpService::new(history_repo(), McpConfig::default());
        let first = payload(history(&service, "prover", json!({"task_id":"t", "limit":2})).await);
        assert_eq!(
            first["failures"],
            json!([{"node_id":"A", "failure_class":"LOCAL_STUCK", "count":2, "latest_id":5}])
        );
        assert_eq!(first.get("next_cursor"), Some(&Value::Null));
        assert_eq!(first["entries"][0]["id"], 5);
        assert_eq!(first["entries"][0]["is_current_version"], true);
        assert_eq!(first["entries"][1]["node_id"], "B");
        assert_eq!(first["entries"][1]["current_version"], 2);
        assert_eq!(first["entries"][1]["is_current_version"], false);
        assert_eq!(first["next_before_id"], 3);
        assert_eq!(first["reference_only"], true);
        assert_eq!(first["source_signature_available"], false);
        let last = payload(
            history(
                &service,
                "planner",
                json!({
                    "task_id":"t", "limit":2, "before_id":first["next_before_id"]
                }),
            )
            .await,
        );
        assert_eq!(last["entries"][0]["id"], 2);
        assert_eq!(last["entries"][1]["id"], 1);
        assert_eq!(last["next_before_id"], Value::Null);
        let filtered = payload(
            history(
                &service,
                "admin",
                json!({
                    "task_id":"t","node_id":"A", "version":1, "failure_class":"LOCAL_STUCK",
                    "strategy_fingerprint":"a%_b",
                }),
            )
            .await,
        );
        assert_eq!(filtered["entries"].as_array().unwrap().len(), 1);
        assert_eq!(filtered["entries"][0]["id"], 1);
        for needle in ["aXXb", "A%_b", "a%", "", " a%_b"] {
            let page = payload(
                history(
                    &service,
                    "prover",
                    json!({
                        "task_id":"t", "strategy_fingerprint":needle
                    }),
                )
                .await,
            );
            assert_eq!(page["entries"], json!([]));
            assert_eq!(page["next_before_id"], Value::Null);
        }
    }

    #[tokio::test]
    async fn failure_history_bounds_peer_data_before_annotating_visible_jobs() {
        let repo = history_repo();
        let visible = "vj_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        repo.seed(|s| {
            s.public_jobs.insert(
                visible.into(),
                (
                    String::new(),
                    PublicVerificationJobRecord {
                        job_id: visible.into(),
                        authenticated_member: Some("ada".into()),
                        ..Default::default()
                    },
                ),
            );
        });
        let service = McpService::new(repo.clone(), McpConfig::default());
        let page = payload(history(&service, "prover", json!({"task_id":"t","limit":1})).await);
        let row = &page["entries"][0];
        let delimiter = page["untrusted_data_delimiter"].as_str().unwrap();
        let wrapped = |text: &str| format!("<{delimiter}>\n{text}\n</{delimiter}>");
        assert!(delimiter.starts_with("PM_UNTRUSTED_"));
        assert_eq!(row["strategy_fingerprint"], wrapped("a%_b"));
        assert_eq!(row["truncated_fields"], json!(["tried_approach"]));
        assert_eq!(
            row["[AGENT-HYPOTHESIS]"]["tried_approach"],
            wrapped(&"😀".repeat(240))
        );
        assert_eq!(
            row["[AGENT-HYPOTHESIS]"]["compiler_fact"],
            wrapped("observation")
        );
        assert!(row.get("[COMPILER-VERIFIED]").is_none());
        assert_eq!(row["count_counterexample"]["instance"], wrapped("toy"));
        assert_eq!(row["count_counterexample"]["disposition"], "CONFIRMED");
        assert_eq!(
            row["verification_job_refs"],
            json!([{"job_id":visible, "caller_readable":true}])
        );
        repo.seed(|s| assert_eq!(s.owner_batches, [1]));
    }

    #[tokio::test]
    async fn failure_history_rejects_foreign_nodes_and_invalid_filters_before_reading() {
        let service = McpService::new(history_repo(), McpConfig::default());
        for role in ["verifier", "trusted_verifier", "draft_verifier", "unknown"] {
            let denied = history(&service, role, json!({"task_id":"t"})).await;
            assert_eq!(denied["error"]["code"], -32003);
        }
        for args in [json!({}), json!({"task_id":"t","unknown":true})] {
            assert_eq!(
                history(&service, "prover", args).await["error"]["code"],
                -32602
            );
        }
        for mut args in [
            json!({"limit":null}),
            json!({"limit":51}),
            json!({"limit":true}),
            json!({"limit":1.0}),
            json!({"version":0}),
            json!({"version":u64::MAX}),
            json!({"version":true}),
            json!({"before_id":-1}),
            json!({"before_id":u64::MAX}),
            json!({"before_id":"3"}),
            json!({"node_id":""}),
            json!({"node_id":1}),
            json!({"node_id":" C "}),
            json!({"node_id":"A".repeat(129)}),
            json!({"failure_class":"unknown"}),
            json!({"failure_class":false}),
            json!({"strategy_fingerprint":3}),
            json!({"strategy_fingerprint":"😀".repeat(97)}),
        ] {
            args["task_id"] = json!("t");
            let bad = history(&service, "prover", args.clone()).await;
            assert_eq!(bad["result"]["isError"], true, "{args}");
        }
        for args in [
            json!({"task_id":"absent"}),
            json!({"task_id":"t","node_id":"missing"}),
            json!({"task_id":"t","node_id":"C"}),
        ] {
            let bad = history(&service, "prover", args).await;
            assert_eq!(bad["result"]["isError"], true);
        }
        let empty = payload(
            history(
                &service,
                "prover",
                json!({"task_id":"t",
                    "before_id":i64::MAX, "version":i64::MAX, "strategy_fingerprint":"😀".repeat(96)
                }),
            )
            .await,
        );
        assert_eq!(empty["entries"], json!([]));
    }

    #[tokio::test]
    async fn failure_history_default_page_hides_the_lookahead() {
        let repo = history_repo();
        repo.seed(|s| {
            s.negative_cache_entries = (1..=21)
                .map(|id| OverviewNegativeCacheRecord {
                    id,
                    node_id: "A".into(),
                    version: 1,
                    failure_class: "LOCAL_STUCK".into(),
                    ..Default::default()
                })
                .collect();
        });
        let service = McpService::new(repo, McpConfig::default());
        let page = payload(history(&service, "prover", json!({"task_id":"t"})).await);
        assert_eq!(page["entries"].as_array().unwrap().len(), 20);
        assert_eq!(page["next_before_id"], 2);
    }

    #[tokio::test]
    async fn report_then_list_pins_the_source_version_and_evicts_per_node() {
        let repo = MockNodeWriteRepo::new();
        let node_id = format!("N-{}", "x".repeat(126));
        repo.seed(|s| {
            s.tasks.insert(
                "t".into(),
                MockProofTask {
                    task_id: "t".into(),
                    ..Default::default()
                },
            );
            s.nodes.insert(
                node_id.clone(),
                MockProofNode {
                    task_id: "t".into(),
                    node_id: node_id.clone(),
                    version: 1,
                    status: "LEASED".into(),
                    claimed_by: Some("ada".into()),
                    lease_expires_at: Some(100.),
                    ..Default::default()
                },
            );
        });
        let service = McpService::new(repo.clone(), McpConfig::default());
        let reader = session("ada", "prover");
        let query = json!({"task_id":"t", "node_id":node_id, "limit":50});
        for i in 1..=33 {
            let reported = payload(reply(
                service
                    .dispatch(
                        &reader,
                        &json!({
                            "jsonrpc":"2.0","id":i,"method":"tools/call",
                            "params":{"name":"report_failure","arguments":{
                                "node_id":node_id, "failure_class":"LOCAL_STUCK",
                                "strategy_fingerprint":format!("route-{i}"), "release":i==33,
                            }}
                        }),
                        10.,
                    )
                    .await,
            ));
            if i == 1 {
                let one = payload(history(&service, "prover", query.clone()).await);
                assert_eq!(one["entries"][0]["id"], reported["failure_id"]);
                assert_eq!(one["entries"][0]["version"], 1);
            }
            if i == 2 {
                repo.seed(|s| s.nodes.get_mut(&node_id).unwrap().version = 2);
            }
        }
        let page = payload(history(&service, "prover", query).await);
        assert_eq!(page["entries"].as_array().unwrap().len(), 32);
        assert_eq!(page["entries"][31]["id"], 2);
        assert_eq!(page["entries"][31]["version"], 1);
        assert_eq!(page["entries"][31]["is_current_version"], false);
        assert_eq!(page["failures"][0]["count"], 31);
        assert_eq!(page["next_before_id"], Value::Null);
    }
}
