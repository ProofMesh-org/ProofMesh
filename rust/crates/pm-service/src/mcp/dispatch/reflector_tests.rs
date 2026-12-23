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
        let McpOutcome::Reply(reply) = initialize::reply(&session, json!(1), &json!({})) else {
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
