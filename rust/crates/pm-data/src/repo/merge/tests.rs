use super::*;

fn sample_merge_node(id: &str, root: bool, seq: i64) -> MergeNode {
    MergeNode {
        id: id.into(),
        root,
        statement: "True".into(),
        imports: vec![],
        deps: vec![],
        children: vec![],
        body: Some("by trivial".into()),
        helpers: String::new(),
        decomposed: false,
        seq,
        version: 1,
        lease_epoch: 0,
        verification_run: None,
    }
}

fn sample_merge_task(nodes: Vec<MergeNode>) -> MergeTask {
    MergeTask {
        task_id: "L-test".into(),
        merge_version: 1,
        module_name: "Test".into(),
        frozen_statement: "True".into(),
        imports: vec![],
        allowed_imports: vec![],
        shared_prelude: String::new(),
        nodes,
    }
}

#[test]
fn merge_root_node_id_extracts_root_for_verification() {
    let task = sample_merge_task(vec![
        sample_merge_node("child-1", false, 2),
        sample_merge_node("root-1", true, 1),
    ]);
    assert_eq!(merge_root_node_id(&task), Some("root-1"));

    let no_root = sample_merge_task(vec![sample_merge_node("child-1", false, 2)]);
    assert_eq!(merge_root_node_id(&no_root), None);
}
