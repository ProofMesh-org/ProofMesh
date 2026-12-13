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
