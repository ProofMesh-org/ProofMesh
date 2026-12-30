#[test]
fn assembles_glue_obligation_with_deps_shared_children_and_holes() {
    let ctx = DecompositionVerificationContext {
        leaf: LeafVerificationContext {
            node_id: "root_node".into(),
            task_id: "task-1".into(),
            statement: "theorem target (n : Nat) : n + 0 = n".into(),
            node_imports: vec!["Mathlib".into()],
            task_imports: vec!["Mathlib".into()],
            allowed_imports: vec!["Mathlib".into()],
            backend: "lean".into(),
            deps: vec![LeafDependencyStatement {
                node_id: "dep_a".into(),
                statement: "True".into(),
                imports: vec![],
            }],
            ..Default::default()
        },
        shared_children: vec![
            // Duplicate of parent dep_a must be bound only once.
            LeafDependencyStatement {
                node_id: "dep_a".into(),
                statement: "True".into(),
                imports: vec![],
            },
            LeafDependencyStatement {
                node_id: "shared_b".into(),
                statement: "∀ n : Nat, n + 0 = n".into(),
                imports: vec![],
            },
        ],
    };
    let children = vec![ChildNodeSpec {
        node_id: "micro_1234567890abcdef_1".into(),
        statement: "∀ n : Nat, n = n".into(),
        imports: vec![],
        ..Default::default()
    }];
    let assembled = assemble_glue_obligation(
        &ctx,
        &children,
        "by\n  have _ := micro_1234567890abcdef_1\n  exact shared_b",
        "",
        None,
    )
    .unwrap();
    assert!(assembled.source.starts_with("import Mathlib\n"));
    assert!(assembled.effective_imports.contains("Mathlib"));
    assert_eq!(
        assembled.signature,
        "theorem goal (dep_a : (True)) (shared_b : (∀ n : Nat, n + 0 = n)) (micro_1234567890abcdef_1 : (∀ n : Nat, n = n)) : (∀ (n : Nat), (n + 0 = n))"
    );

    // New children, existing dependencies and inlined hypotheses share
    // the same binder namespace. Never silently reassign a glue reference.
    let mut punctuated = children.clone();
    punctuated[0].node_id = "child-1:slot".into();
    let glue =
        assemble_glue_obligation(&ctx, &punctuated, "by exact child_1_slot", "", None).unwrap();
    assert!(glue.signature.contains("(child_1_slot :"));
    for id in ["dep-a", "shared:b", "child_1_slot"] {
        let mut collision = punctuated.clone();
        collision.push(ChildNodeSpec {
            node_id: id.into(),
            statement: "True".into(),
            ..Default::default()
        });
        assert!(
            assemble_glue_obligation(&ctx, &collision, "by trivial", "", None)
                .unwrap_err()
                .to_string()
                .contains("binder collision")
        );
    }

    // Reject invalid public IDs before interpolating any names.
    let bad_id = vec![ChildNodeSpec {
        node_id: "bad child".into(),
        statement: "True".into(),
        ..Default::default()
    }];
    assert!(assemble_glue_obligation(&ctx, &bad_id, "by trivial", "", None).is_err());

    // Reject shadowed child colliding with existing dep.
    let shadowed = vec![ChildNodeSpec {
        node_id: "dep_a".into(),
        statement: "True".into(),
        ..Default::default()
    }];
    assert!(assemble_glue_obligation(&ctx, &shadowed, "by trivial", "", None).is_err());

    // Reject unapproved child import (never expands allowlist).
    let evil_child = vec![ChildNodeSpec {
        node_id: "child_ok".into(),
        statement: "True".into(),
        imports: vec!["Secret.Backdoor".into()],
        ..Default::default()
    }];
    assert!(assemble_glue_obligation(&ctx, &evil_child, "by trivial", "", None).is_err());

    // Reject @[simp] and other attributes on child.statement without mutating ctx.statement.
    for attr_stmt in ["@[simp] True", "@[inline] 1 = 1"] {
        let attr_child = vec![ChildNodeSpec {
            node_id: "child_attr".into(),
            statement: attr_stmt.into(),
            ..Default::default()
        }];
        assert!(
            assemble_glue_obligation(&ctx, &attr_child, "by trivial", "", None).is_err(),
            "expected attribute rejection for child statement `{attr_stmt}`"
        );
    }
}
