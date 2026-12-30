use super::*;

#[test]
fn initialize_scopes_planner_advice_and_keeps_the_shared_split_check() {
    for (role, instance, planner) in [
        ("planner", false, true),
        ("admin", false, true),
        ("planner", true, false),
        ("prover", false, false),
    ] {
        let session = McpSession::from_auth(AuthContext {
            primary_role: Some(role.into()),
            instance_enabled: instance.then_some(true),
            ..Default::default()
        });
        let McpOutcome::Reply(reply) = initialize::reply(&session, json!(1), &json!({}), false)
        else {
            panic!("missing initialize reply")
        };
        let prompt = reply["result"]["instructions"].as_str().unwrap();
        assert!(prompt.contains("Reflector self-check"));
        assert_eq!(prompt.contains(catalog::PLANNER_REFLECTOR), planner);
        let replan = tool_schema::definition("replan_node", &session);
        assert_eq!(
            replan["description"]
                .as_str()
                .unwrap()
                .contains("Reflector"),
            planner
        );
        let split = tool_schema::definition("decompose_node", &session);
        assert!(split["description"]
            .as_str()
            .unwrap()
            .contains("REFLECTOR_"));
    }
}

#[test]
fn dynamic_rewards_change_discovery_and_preserve_legacy_schema() {
    let session = McpSession::from_auth(AuthContext {
        primary_role: Some("prover".into()),
        ..Default::default()
    });
    let McpOutcome::Reply(reply) = initialize::reply(&session, json!(1), &json!({}), true) else {
        panic!("missing initialize reply")
    };
    let instructions = reply["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("HIGH_BOUNTY"));
    assert!(instructions.contains("30-minute"));
    for tool in ["list_work", "inspect_task", "claim_node", "submit_proof"] {
        let legacy = tool_schema::definition(tool, &session);
        assert_eq!(
            tool_schema::definition_for_mode(tool, &session, false),
            legacy
        );
        let dynamic = tool_schema::definition_for_mode(tool, &session, true);
        assert_ne!(dynamic["description"], legacy["description"]);
        assert_eq!(dynamic["inputSchema"], legacy["inputSchema"]);
    }
    assert_ne!(
        session.tools_hash(),
        tool_schema::tools_hash_for_session(&session, true)
    );
}
