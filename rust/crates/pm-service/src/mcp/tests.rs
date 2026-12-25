use super::*;
#[test]
fn job_id_boundaries_and_row_budget() {
    let id = format!("vj_{}", "a".repeat(32));
    for bad in [
        format!("foo{id}"),
        format!("{id}_"),
        format!("{id}x"),
        format!("vj_{}", "A".repeat(32)),
        format!("_{id}"),
    ] {
        let mut ids = BTreeSet::new();
        assert!(!collect_verification_job_ids(&bad, &mut ids, 32));
        assert!(ids.is_empty());
    }
    let values: Vec<_> = (0..33).map(|i| format!("(vj_{i:032x})")).collect();
    let mut ids = BTreeSet::new();
    assert!(!collect_verification_job_ids(
        &values[..32].join(","),
        &mut ids,
        32
    ));
    assert_eq!(ids.len(), 32);
    assert!(collect_verification_job_ids(
        &values.join(","),
        &mut ids,
        32
    ));
    assert_eq!(ids.len(), 32);
}

#[test]
fn hidden_history_cannot_starve_a_visible_reference() {
    let mut b = TaskOverviewBundle::default();
    b.nodes.push(OverviewNodeRecord {
        node_id: "n".into(),
        ..Default::default()
    });
    for id in 0..140 {
        b.negative_cache.push(OverviewNegativeCacheRecord {
            node_id: "n".into(),
            id,
            strategy_fingerprint: if id == 139 { "new" } else { "same" }.into(),
            tried_approach: format!("vj_{id:032x}"),
            ..Default::default()
        });
    }
    let ids = overview_job_ids(&b);
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&format!("vj_{:032x}", 139)));
}

#[test]
fn structured_note_does_not_count_as_proof_code() {
    let mut lease =
        json!({"draft_checkpoint":json!({"partial_code":" ","note":"next"}).to_string()});
    annotate_empty_checkpoint(&mut lease);
    assert!(lease["checkpoint_note"].as_str().is_some());
    assert!(lease.get("checkpoint_status").is_none());

    let mut helpers_only = json!({
        "draft_checkpoint": json!({
            "partial_code": "",
            "helpers": "private lemma aux : True := trivial",
            "note": "use aux",
        })
        .to_string()
    });
    annotate_empty_checkpoint(&mut helpers_only);
    assert!(helpers_only.get("checkpoint_note").is_none());
}

#[test]
fn can_create_tasks_enforces_instance_admin_and_planner_kill_switch() {
    let mut instance_admin = McpSession::from_auth(AuthContext {
        member_id: Some("root".into()),
        primary_role: Some("admin".into()),
        roles: BTreeSet::from(["admin".into()]),
        instance_enabled: Some(true),
        agent_id: Some("root:1".into()),
        ..Default::default()
    });
    instance_admin.planner_can_create_tasks = true;
    assert!(!instance_admin.can_create_tasks());

    let mut named_planner = McpSession::from_auth(AuthContext {
        member_id: Some("alice".into()),
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".into()]),
        ..Default::default()
    });
    named_planner.planner_can_create_tasks = false;
    assert!(!named_planner.can_create_tasks());
    named_planner.planner_can_create_tasks = true;
    assert!(named_planner.can_create_tasks());

    let mut named_admin = McpSession::from_auth(AuthContext {
        member_id: Some("root".into()),
        primary_role: Some("admin".into()),
        roles: BTreeSet::from(["admin".into()]),
        ..Default::default()
    });
    named_admin.planner_can_create_tasks = false;
    assert!(named_admin.can_create_tasks());

    let mut host_token = McpSession::from_auth(AuthContext {
        member_id: None,
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".into()]),
        ..Default::default()
    });
    host_token.planner_can_create_tasks = false;
    assert!(host_token.can_create_tasks());

    let mut prover = McpSession::from_auth(AuthContext {
        member_id: Some("bob".into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".into()]),
        ..Default::default()
    });
    prover.planner_can_create_tasks = true;
    assert!(!prover.can_create_tasks());
}
