use super::*;
use crate::auth::AuthContext;
use pm_domain::ChildNodeSpec;
use std::collections::BTreeSet;

fn children(ids: &[&str]) -> Vec<ChildNodeSpec> {
    ids.iter()
        .map(|id| ChildNodeSpec {
            node_id: (*id).to_string(),
            ..Default::default()
        })
        .collect()
}

fn child_ids(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| (*id).to_string()).collect()
}

#[test]
fn refinement_keep_child_id_accepts_only_new_children() {
    let children = children(&["c1", "c2"]);
    let shared = child_ids(&["sh"]);

    assert_eq!(
        parse_refinement_keep_child_id(&json!({}), &children, &shared).unwrap(),
        None
    );
    assert_eq!(
        parse_refinement_keep_child_id(&json!({"keep_child_id": null}), &children, &shared)
            .unwrap(),
        None
    );
    assert_eq!(
        parse_refinement_keep_child_id(
            &json!({"keep_child_id": "c1", "keep_fallback": "rollback"}),
            &children,
            &shared,
        )
        .unwrap(),
        Some("c1".into())
    );
}

#[test]
fn refinement_keep_child_id_rejects_unknown_shared_and_mixed_options() {
    let children = children(&["c1", "c2"]);
    let shared = child_ids(&["sh", "c1"]);

    for (args, expected) in [
        (json!({"keep_child_id": "sh"}), "child_specs"),
        (json!({"keep_child_id": "c1"}), "shared_child_ids"),
        (json!({"keep_child_id": "missing"}), "child_specs"),
        (json!({"keep_child_id": ""}), "keep_child_id"),
        (json!({"keep_child_id": 7}), "keep_child_id"),
        (
            json!({"keep_child_id": "c1", "keep_hole": "h"}),
            "keep_hole",
        ),
        (
            json!({"keep_child_id": "c1", "keep_fallback": "open"}),
            "keep_fallback",
        ),
        (json!({"keep_fallback": 7}), "keep_fallback"),
    ] {
        let err = parse_refinement_keep_child_id(&args, &children, &shared)
            .expect_err(&format!("{args} must be rejected"));
        let message = err.to_string();
        assert!(
            message.contains(expected),
            "{args} => {message} (expected {expected})"
        );
    }
}

#[test]
fn decompose_schema_advertises_refinement_keep_child_id() {
    let session = McpSession::from_auth(AuthContext {
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".to_string()]),
        ..Default::default()
    });
    let definition = tool_schema::definition("decompose_node", &session);
    let properties = &definition["inputSchema"]["properties"];
    assert_eq!(properties["keep_child_id"]["type"], "string");
    assert!(definition["description"]
        .as_str()
        .unwrap()
        .contains("keep_child_id"));
}
