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
fn merge_root_node_id_extracts_root_for_pre_lock() {
    let task = sample_merge_task(vec![
        sample_merge_node("child-1", false, 2),
        sample_merge_node("root-1", true, 1),
    ]);
    assert_eq!(merge_root_node_id(&task), Some("root-1"));

    let no_root = sample_merge_task(vec![sample_merge_node("child-1", false, 2)]);
    assert_eq!(merge_root_node_id(&no_root), None);
}

#[test]
fn finish_merge_locks_root_node_for_key_share_before_updating_tasks() {
    assert_eq!(
        LOCK_MERGE_ROOT_FOR_KEY_SHARE,
        "SELECT 1 FROM nodes WHERE node_id = $1 FOR KEY SHARE"
    );
    // Structural guard ensuring `finish_merge` preserves the global `nodes -> tasks`
    // lock order before `UPDATE tasks` and before `INSERT INTO verifications`.
    let source = include_str!("../merge.rs");
    let fn_start = source
        .find("pub async fn finish_merge")
        .expect("finish_merge definition present");
    let body = &source[fn_start..];
    let root_lock_pos = body
        .find("LOCK_MERGE_ROOT_FOR_KEY_SHARE")
        .expect("root FOR KEY SHARE pre-lock present");
    let update_tasks_pos = body
        .find("UPDATE tasks")
        .expect("UPDATE tasks statement present");
    let insert_verif_pos = body
        .find("INSERT INTO verifications")
        .expect("INSERT INTO verifications statement present");
    assert!(
        root_lock_pos < update_tasks_pos && update_tasks_pos < insert_verif_pos,
        "expected nodes FOR KEY SHARE ({root_lock_pos}) < UPDATE tasks ({update_tasks_pos}) < INSERT INTO verifications ({insert_verif_pos})"
    );
}
