//! Zero-database unit tests for `pm-service::mcp` (`#348` Slice 2).

use pm_data::mock::{MockNodeWriteRepo, MockProofNode, MockProofTask};
use pm_service::{
    auth::AuthContext,
    mcp::{
        catalog::{
            tools_for_role, ExplorationDiscovery, McpRoutingPolicy, McpToolRoute, ADMIN_TOOLS,
            COLD_FALLBACK_TOOLS, PLANNER_TOOLS, PROVER_TOOLS, RESEARCH_PLANNER_TOOLS,
            RESEARCH_TOOLS, SCOPED_RESEARCH_TOOLS,
        },
        McpConfig, McpOutcome, McpService, McpSession,
    },
};
use serde_json::{json, Value};

fn auth_for(member: &str, role: &str) -> AuthContext {
    AuthContext {
        member_id: Some(member.into()),
        roles: [role.to_string()].into(),
        primary_role: Some(role.into()),
        ..Default::default()
    }
}

fn unwrap_reply(outcome: McpOutcome) -> Value {
    match outcome {
        McpOutcome::Reply(v) => v,
        other => panic!("expected Reply, got {other:?}"),
    }
}

fn tool_json(reply: &Value) -> Value {
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("tool content text");
    serde_json::from_str(text).expect("valid tool json")
}

#[test]
fn tool_catalog_counts_and_role_pruning_match_interface_contract() {
    assert_eq!(PROVER_TOOLS.len(), 26);
    assert_eq!(PLANNER_TOOLS.len(), 21);
    assert_eq!(RESEARCH_TOOLS.len(), 10);
    assert_eq!(RESEARCH_PLANNER_TOOLS.len(), 5);
    assert_eq!(SCOPED_RESEARCH_TOOLS.len(), 8);
    assert_eq!(ADMIN_TOOLS.len(), 2);

    let prover = tools_for_role("prover", false, ExplorationDiscovery::Disabled, true);
    assert_eq!(prover.len(), 26);
    assert!(!prover.contains(&"create_task"));
    assert!(!prover.contains(&"publish_global_notice"));

    // Planner without allow_agent_approve_replan hides review_replan_proposal.
    let planner = tools_for_role("planner", false, ExplorationDiscovery::Disabled, true);
    assert_eq!(planner.len(), 26 + 21 - 1);
    assert!(!planner.contains(&"review_replan_proposal"));
    assert!(planner.contains(&"create_task"));

    // Planner with can_create_tasks=false hides create_task.
    let planner_no_create = tools_for_role("planner", true, ExplorationDiscovery::Enabled, false);
    assert!(!planner_no_create.contains(&"create_task"));
    assert!(planner_no_create.contains(&"review_replan_proposal"));
    assert!(planner_no_create.contains(&"delegate_exploration"));

    // Admin sees prover + planner + admin tools.
    let admin = tools_for_role("admin", true, ExplorationDiscovery::Disabled, true);
    assert_eq!(admin.len(), 26 + 21 + 2);
    assert!(admin.contains(&"publish_global_notice"));

    // Research session sees SCOPED_TOOLS (8) + get_decomposition_guide = 9.
    let scoped = tools_for_role(
        "research_session",
        false,
        ExplorationDiscovery::Enabled,
        true,
    );
    assert_eq!(scoped.len(), 9);
    assert!(scoped.contains(&"get_decomposition_guide"));
    assert!(!scoped.contains(&"claim_exploration"));

    // Research handoff sees only list_exploration & publish_exploration.
    let handoff = tools_for_role(
        "research_handoff",
        false,
        ExplorationDiscovery::Enabled,
        true,
    );
    assert_eq!(handoff, vec!["list_exploration", "publish_exploration"]);
}

#[test]
fn cold_domains_always_route_to_python_fallback() {
    // Even if someone attempts to force-add cold tools into native policy, they remain Fallback.
    let policy = McpRoutingPolicy::new(
        COLD_FALLBACK_TOOLS
            .iter()
            .copied()
            .chain(["claim_node", "renew_lease"]),
    );
    for cold in COLD_FALLBACK_TOOLS {
        assert_eq!(
            policy.route(cold),
            McpToolRoute::FallbackPython,
            "{cold} must never run natively in Phase 3"
        );
    }
    assert_eq!(policy.route("claim_node"), McpToolRoute::NativeRust);
    assert_eq!(
        McpRoutingPolicy::fallback_all().route("claim_node"),
        McpToolRoute::FallbackPython
    );
}

#[tokio::test]
async fn jsonrpc_protocol_errors_rbac_and_fallback_routing() {
    let svc = McpService::new(MockNodeWriteRepo::new(), McpConfig::default());
    let prover = McpSession::from_auth(auth_for("ada", "prover"));
    let now = 1_000.0;

    // Invalid JSON-RPC envelope & invalid id -> -32600.
    let bad = unwrap_reply(svc.dispatch(&prover, &json!({"method": "ping"}), now).await);
    assert_eq!(bad["error"]["code"], -32600);
    let bad_id = unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": true, "method": "ping"}),
            now,
        )
        .await,
    );
    assert_eq!(bad_id["error"]["code"], -32600);

    // Notification without `id` returns NotificationAccepted.
    assert_eq!(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            now,
        )
        .await,
        McpOutcome::NotificationAccepted
    );

    // Verifier role is rejected with JSON-RPC -32003.
    let verifier = McpSession::from_auth(auth_for("v1", "trusted_verifier"));
    let denied = unwrap_reply(
        svc.dispatch(
            &verifier,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            now,
        )
        .await,
    );
    assert_eq!(denied["error"]["code"], -32003);

    // Unknown method -> -32601; unknown tool -> -32602.
    let unknown_method = unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "nope"}),
            now,
        )
        .await,
    );
    assert_eq!(unknown_method["error"]["code"], -32601);

    let unknown_tool = unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "no_such_tool", "arguments": {}}}),
            now,
        )
        .await,
    );
    assert_eq!(unknown_tool["error"]["code"], -32602);

    // Prover calling planner tool -> -32003.
    let forbid_planner = unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "reflect_route", "arguments": {}}}),
            now,
        )
        .await,
    );
    assert_eq!(forbid_planner["error"]["code"], -32003);

    // Planner calling cold tool `reflect_route` routes cleanly to FallbackPython!
    let planner = McpSession::from_auth(auth_for("lead", "planner"));
    assert_eq!(
        svc.dispatch(
            &planner,
            &json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "reflect_route", "arguments": {"task_id": "t1"}}}),
            now,
        )
        .await,
        McpOutcome::FallbackPython {
            tool_name: "reflect_route".into()
        }
    );

    for field in ["partial_code", "helpers", "note", "tokens_used"] {
        let mut args = json!({"node_id": "n1", "agent_id": "ada:1"});
        args[field] = if field == "tokens_used" {
            json!(1)
        } else {
            json!("example")
        };
        let checkpoint = json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {
            "name": "save_checkpoint", "arguments": args
        }});
        assert_eq!(
            svc.dispatch(&prover, &checkpoint, now).await,
            McpOutcome::FallbackPython {
                tool_name: "save_checkpoint".into()
            }
        );
    }

    // Prover spoofing another member's agent_id -> -32003.
    let spoof = unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "claim_next_node", "arguments": {"agent_id": "bob:1"}}}),
            now,
        )
        .await,
    );
    assert_eq!(spoof["error"]["code"], -32003);
}

#[tokio::test]
async fn native_mcp_proof_lifecycle_and_disconnect_replay() {
    let repo = MockNodeWriteRepo::new();
    repo.seed(|s| {
        s.tasks.insert(
            "t1".into(),
            MockProofTask {
                task_id: "t1".into(),
                priority: 50,
                ..Default::default()
            },
        );
        s.nodes.insert(
            "n1".into(),
            MockProofNode {
                node_id: "n1".into(),
                task_id: "t1".into(),
                statement: "theorem goal : True := by sorry".into(),
                seq: 1,
                ..Default::default()
            },
        );
    });
    let svc = McpService::new(repo, McpConfig::default());
    let prover = McpSession::from_auth(auth_for("ada", "prover"));
    let now = 2_000.0;

    // 1. initialize + ping + report_presence.
    let init = unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": "init-1", "method": "initialize", "params": {"protocolVersion": "2025-11-25"}}),
            now,
        )
        .await,
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(init["result"]["serverInfo"]["name"], "ProofMesh");

    let pres = tool_json(&unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                "name": "report_presence",
                "arguments": {"model_id": "gpt-6.2-astra", "harness": "codex"}
            }}),
            now,
        )
        .await,
    ));
    assert_eq!(pres["ok"], true);

    // 2. list_open_nodes -> claim_next_node -> list_active_leases -> renew_lease.
    let open = tool_json(&unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
                "name": "list_open_nodes",
                "arguments": {"task_id": "t1"}
            }}),
            now,
        )
        .await,
    ));
    assert_eq!(open["nodes"].as_array().unwrap().len(), 1);

    let claimed = tool_json(&unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {
                "name": "claim_next_node",
                "arguments": {"agent_id": "ada:1", "model_id": "gpt-6.2-astra", "harness": "codex"}
            }}),
            now,
        )
        .await,
    ));
    assert_eq!(claimed["node_id"], "n1");
    assert_eq!(claimed["lease_epoch"], 1);

    let active = tool_json(&unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {
                "name": "list_active_leases",
                "arguments": {}
            }}),
            now + 5.0,
        )
        .await,
    ));
    assert_eq!(active["leases"].as_array().unwrap().len(), 1);

    let renewed = tool_json(&unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {
                "name": "renew_lease",
                "arguments": {"node_id": "n1", "agent_id": "ada:1", "lease_epoch": 1}
            }}),
            now + 10.0,
        )
        .await,
    ));
    assert_eq!(renewed["status"], "LEASED");

    // 3. save_checkpoint(release=true, submission_id) + disconnect replay idempotency.
    let cp_call = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {
        "name": "save_checkpoint",
        "arguments": {
            "node_id": "n1",
            "agent_id": "ada:1",
            "lease_epoch": 1,
            "release": true,
            "input_tokens": 100,
            "output_tokens": 50,
            "submission_id": "cp-sub-1"
        }
    }});
    let mut save_draft = cp_call.clone();
    save_draft["params"]["arguments"] =
        json!({"node_id": "n1", "agent_id": "ada:1", "checkpoint": "by trivial"});
    let saved = tool_json(&unwrap_reply(
        svc.dispatch(&prover, &save_draft, now + 16.0).await,
    ));
    assert_eq!(saved["released"], false);
    let cp1 = tool_json(&unwrap_reply(
        svc.dispatch(&prover, &cp_call, now + 20.0).await,
    ));
    assert_eq!(cp1["released"], true);
    assert_eq!(cp1["replayed"], false);

    let cp2 = tool_json(&unwrap_reply(
        svc.dispatch(&prover, &cp_call, now + 25.0).await,
    ));
    assert_eq!(cp2["replayed"], true);
    assert_eq!(cp2["lease_epoch"], 1);

    // 4. claim_node -> report_failure -> post_note -> list_notes.
    let reclaimed = tool_json(&unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": {
                "name": "claim_node",
                "arguments": {"node_id": "n1", "agent_id": "ada:2"}
            }}),
            now + 30.0,
        )
        .await,
    ));
    assert_eq!(reclaimed["lease_epoch"], 2);
    assert_eq!(reclaimed["draft_checkpoint"], "by trivial");

    let fail_out = tool_json(&unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {
                "name": "report_failure",
                "arguments": {
                    "node_id": "n1",
                    "agent_id": "ada:2",
                    "lease_epoch": 2,
                    "failure_class": "LOCAL_STUCK",
                    "tried_approach": "simp",
                    "release": true
                }
            }}),
            now + 40.0,
        )
        .await,
    ));
    assert_eq!(fail_out["released"], true);

    let posted = tool_json(&unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {
                "name": "post_note",
                "arguments": {
                    "task_id": "t1",
                    "node_id": "n1",
                    "kind": "proof_idea",
                    "content": "try omega"
                }
            }}),
            now + 45.0,
        )
        .await,
    ));
    assert_eq!(posted["note_id"], 1);

    let listed = tool_json(&unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {
                "name": "list_notes",
                "arguments": {"task_id": "t1"}
            }}),
            now + 50.0,
        )
        .await,
    ));
    assert_eq!(listed["notes"].as_array().unwrap().len(), 1);
}
