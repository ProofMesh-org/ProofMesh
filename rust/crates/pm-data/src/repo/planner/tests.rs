use super::helpers::canonical_node_lock_order;

#[test]
fn canonical_node_lock_order_sorts_ascending_and_deduplicates() {
    let input = vec![
        "node-c".to_string(),
        "node-a".to_string(),
        "node-b".to_string(),
        "node-a".to_string(),
        "node-c".to_string(),
    ];
    assert_eq!(
        canonical_node_lock_order(input),
        vec![
            "node-a".to_string(),
            "node-b".to_string(),
            "node-c".to_string(),
        ]
    );
    assert!(canonical_node_lock_order(Vec::new()).is_empty());
    assert_eq!(
        canonical_node_lock_order(vec!["only".to_string()]),
        vec!["only".to_string()]
    );
}

#[test]
fn resolve_failure_aggregate_locks_canonical_nodes_before_tasks_for_share() {
    let source = include_str!("../planner.rs");
    let impl_start = source
        .find("impl PlannerWriteRepository for PgRepositories")
        .expect("PgRepositories impl present");
    let impl_body = &source[impl_start..];
    let fn_start = impl_body
        .find("async fn resolve_failure_aggregate(")
        .expect("resolve_failure_aggregate impl present");
    let fn_end = impl_body[fn_start..]
        .find("async fn node_task_id(")
        .expect("resolve_failure_aggregate end boundary");
    let body = &impl_body[fn_start..fn_start + fn_end];
    let sort_pos = body
        .find("canonical_node_lock_order(")
        .expect("paused node_ids must be canonicalized before row locking");
    let node_lock_pos = body
        .find("ORDER BY node_id ASC")
        .expect("nodes ORDER BY node_id ASC FOR UPDATE lock present");
    let task_share_pos = body
        .find("FROM tasks WHERE task_id = $1 FOR SHARE")
        .expect("tasks FOR SHARE lock present");
    assert!(
        sort_pos < node_lock_pos,
        "expected canonical_node_lock_order ({sort_pos}) before nodes FOR UPDATE ({node_lock_pos})"
    );
    assert!(
        node_lock_pos < task_share_pos,
        "expected nodes FOR UPDATE ({node_lock_pos}) before tasks FOR SHARE ({task_share_pos})"
    );
}
