//! Standalone synthetic client of the pinned Lean workbench. No PM dependency.
use bench_lean4::{
    assembly::{assemblable_set, AssemblyNode},
    skeleton::expand_skeleton,
};

fn main() {
    let samples: Vec<u32> = std::env::args()
        .skip(1)
        .map(|s| s.parse().unwrap())
        .collect();
    let [a, b, c, d] = samples[..] else {
        panic!("expected four sample indices")
    };
    let skeleton = format!(
        "by\n  have h1 : ({a} : Nat) + 2 = {b} := by sorry\n  have h2 : ({c} : Nat) + 2 = {d} := by sorry\n  exact ⟨h1, h2⟩"
    );
    let plan = expand_skeleton(&skeleton, "chore", &["Init".into()], "sample").unwrap();
    assert_eq!(plan.children.len(), 2);
    let mut nodes = vec![AssemblyNode {
        node_id: "sample_spacing",
        parent_node_id: None,
        depends_on: &[],
        status: "DECOMPOSED",
        shared_children: vec![],
        has_assembly_body: true,
    }];
    for child in &plan.children {
        nodes.push(AssemblyNode {
            node_id: &child.node_id,
            parent_node_id: Some("sample_spacing"),
            depends_on: &child.depends_on,
            status: "OPEN",
            shared_children: vec![],
            has_assembly_body: false,
        });
        println!("{}\t{}", child.node_id, child.statement);
    }
    assert!(assemblable_set(&nodes).is_empty());
}
