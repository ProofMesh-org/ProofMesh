use super::*;
use pm_domain::LeafDependencyStatement;
use serde_json::json;

#[test]
fn refutation_negates_the_whole_statement_with_deps_outside_not() {
    let mut leaf = LeafVerificationContext {
        node_id: "simple".into(),
        statement: "theorem bad (n : Nat) : n + 1 ≤ 2 * n -- frozen".into(),
        node_imports: vec!["Init".into()],
        ..Default::default()
    };
    let body = "by\n  intro h\n  exact Nat.not_succ_le_zero 0 (h 0)";
    let named = assemble_refutation_obligation(&leaf, body).unwrap();
    assert_eq!(
        named.signature,
        "theorem bad : ¬ (∀ (n : Nat), (n + 1 ≤ 2 * n))"
    );
    assert_eq!(
        named.source,
        concat!(
            "import Init\nsection\n",
            "theorem bad : ¬ (∀ (n : Nat), (n + 1 ≤ 2 * n)) :=\n",
            "  by\n    intro h\n    exact Nat.not_succ_le_zero 0 (h 0)\nend\n"
        )
    );
    leaf.deps.push(LeafDependencyStatement {
        node_id: "prior".into(),
        statement: "True".into(),
        ..Default::default()
    });
    let conditional = assemble_refutation_obligation(&leaf, body).unwrap();
    assert_eq!(
        conditional.signature,
        "theorem goal (prior : (True)) : (¬ (∀ (n : Nat), (n + 1 ≤ 2 * n)))"
    );
    leaf.statement = "True → False".into();
    assert!(
        assemble_refutation_obligation(&leaf, "by exact fun h => h trivial")
            .unwrap()
            .signature
            .ends_with("¬ (True → False)")
    );
    for invalid in [
        "0",
        "by sorry",
        "by admit",
        "by\n  exact sorryAx _ true",
        "theorem t : True := by trivial",
    ] {
        assert!(
            assemble_refutation_obligation(&leaf, invalid).is_err(),
            "{invalid}"
        );
    }
    leaf.statement = "theorem invalid".into();
    assert!(assemble_refutation_obligation(&leaf, body).is_err());
}

#[test]
fn assembles_isolated_leaf_with_deps_helpers_sanitized_binders_and_hygiene() {
    let ctx = LeafVerificationContext {
        node_id: "node-leaf-1".into(),
        task_id: "task-1".into(),
        node_version: 2,
        lease_epoch: 3,
        status: "LEASED".into(),
        claimed_by: Some("Ada:1".into()),
        lease_expires_at: Some(2000.0),
        model_id: String::new(),
        max_verify_attempts: None,
        verify_attempts_used: 0,
        session_deadline_at: None,
        statement: "2 + 2 = 4".into(),
        node_imports: vec!["Mathlib".into()],
        task_imports: vec!["Init".into()],
        allowed_imports: vec!["Init".into(), "Mathlib".into()],
        shared_prelude: "@[simp] lemma pmShared : 4 = 4 := rfl".into(),
        module_name: "Demo".into(),
        backend: "lean".into(),
        deps: vec![LeafDependencyStatement {
            node_id: "dep-leaf:1".into(),
            statement: "1 + 1 = 2".into(),
            imports: vec!["Std".into()],
        }],
    };

    let assembled = assemble_leaf_obligation(
        &ctx,
        "by exact rfl",
        "@[simp] lemma aux : True := trivial",
        None,
    )
    .unwrap();
    assert!(assembled.source.starts_with("import Mathlib\nimport Std\n"));
    assert!(assembled.allowed_imports.contains("Std"));
    assert!(assembled.source.contains("namespace ProofMesh.Shared\n"));
    assert!(assembled
        .source
        .contains("@[local simp] lemma pmShared : 4 = 4 := rfl"));
    assert!(assembled
        .source
        .contains("namespace ProofMesh.Node_node_leaf_1\n"));
    assert!(assembled.source.contains("example : Prop := (1 + 1 = 2)\n"));
    assert!(assembled
        .source
        .contains("private abbrev proofMeshFrozenType : Prop :="));
    assert!(assembled.source.contains("@[local simp] lemma aux"));
    assert!(!assembled.source.contains("@[simp]"));
    assert_eq!(
        assembled.signature,
        "theorem goal (dep_leaf_1 : (1 + 1 = 2)) : 2 + 2 = 4"
    );
    assert!(assembled
        .source
        .contains("example : proofMeshFrozenType := @goal\n"));
    assert_eq!(
        assembled.content_sha256,
        hex::encode(Sha256::digest(assembled.source.as_bytes()))
    );
}

#[test]
fn rejects_unapproved_submitted_imports_and_executor_unsafe_helper_modifiers() {
    let ctx = LeafVerificationContext {
        node_id: "n-1".into(),
        task_id: "t-1".into(),
        statement: "True".into(),
        node_imports: vec!["Mathlib".into()],
        task_imports: vec!["Mathlib".into()],
        allowed_imports: vec![],
        backend: "lean".into(),
        ..Default::default()
    };

    // Prover cannot inject unapproved imports when task.allowed_imports is empty.
    assert!(
        assemble_leaf_obligation(&ctx, "by trivial", "", Some(&["CustomSecret.Mod".into()]),)
            .is_err()
    );

    // `private`, `mutual`, `protected`, global `instance` rejected before dispatch.
    for bad_helper in [
        "private lemma aux : True := trivial",
        "mutual\ndef a : Nat := 0\nend",
        "protected lemma aux : True := trivial",
        "instance : Inhabited Unit := ⟨()⟩",
    ] {
        assert!(
            assemble_leaf_obligation(&ctx, "by trivial", bad_helper, None).is_err(),
            "expected rejection for helper: {bad_helper}"
        );
    }
    // `local instance` and `open scoped` inside ProofMeshHelpers are permitted.
    assert!(assemble_leaf_obligation(
        &ctx,
        "by trivial",
        "open scoped BigOperators\nlocal instance : Inhabited Unit := ⟨()⟩",
        None,
    )
    .is_ok());

    // Dotted namespace scope escapes are rejected before assembly, while
    // balanced dotted namespaces are permitted.
    for bad_scope in [
        "namespace A.B\nlemma aux : True := trivial\nend B",
        "namespace A\nend A.B",
        "def s := \"\nnamespace Node_n_1\n\"\nend Node_n_1",
        "def s := r#\"\nnamespace Foo\n\"#\nend Foo",
        "def s := \"/-\"\nprivate lemma hidden : True := trivial",
    ] {
        assert!(
            assemble_leaf_obligation(&ctx, "by trivial", bad_scope, None).is_err(),
            "expected scope rejection for helper: {bad_scope}"
        );
    }
    for good_scope in [
        "namespace A.B\nlemma aux : True := trivial\nend B\nend A",
        "namespace A.B\nlemma aux : True := trivial\nend A.B",
        "def msg : String := \"private export instance namespace Fake\"",
    ] {
        assert!(
            assemble_leaf_obligation(&ctx, "by trivial", good_scope, None).is_ok(),
            "expected scope acceptance for helper: {good_scope}"
        );
    }

    // String literals in theorem statements (including `--`) remain verbatim.
    let str_ctx = LeafVerificationContext {
        statement: "theorem str_len : \"--\".length = 2".into(),
        ..ctx.clone()
    };
    let str_assembled = assemble_leaf_obligation(&str_ctx, "by decide", "", None).unwrap();
    assert_eq!(
        str_assembled.signature,
        "theorem str_len : \"--\".length = 2"
    );
}

#[test]
fn named_root_theorem_with_binders_uses_root_section_and_valid_contract() {
    let ctx = LeafVerificationContext {
        node_id: "root-1".into(),
        task_id: "t-1".into(),
        statement: "theorem sample_gap_1 (n : Nat) (h : n = n) : n + 0 = n".into(),
        node_imports: vec!["Mathlib".into()],
        task_imports: vec!["Mathlib".into()],
        backend: "lean".into(),
        ..Default::default()
    };
    let assembled =
        assemble_leaf_obligation(&ctx, "by simp", "lemma h1 : True := trivial", None).unwrap();
    assert!(!assembled.source.contains("namespace ProofMesh.Node_"));
    assert!(assembled
        .source
        .contains("private abbrev proofMeshRootFrozenContract : Prop :=\n  (∀ (n : Nat) (h : n = n), (n + 0 = n))"));
    assert_eq!(
        assembled.signature,
        "theorem sample_gap_1 (n : Nat) (h : n = n) : n + 0 = n"
    );
    assert!(assembled
        .source
        .contains("example : proofMeshRootFrozenContract := @sample_gap_1\n"));
}

#[test]
fn v4_leaf_proof_anchors_statement_and_imports_to_work_spec() {
    let spec = json!({
        "frozen_statement": "theorem sample_gap_1 : (1000 : Nat) % 2 = 0",
        "imports": ["Init"],
        "allowed_imports": ["Init"]
    });
    let valid = r#"{"frozen_statement":"theorem sample_gap_1 : (1000 : Nat) % 2 = 0","imports":["Init"],"kind":"leaf_proof","proof_body":"by decide"}"#;
    let assembled = assemble_v4_lean_delivery("w-1", "leaf_proof", &spec, valid)
        .unwrap()
        .expect("valid leaf_proof should assemble");
    assert_eq!(
        assembled.signature,
        "theorem sample_gap_1 : (1000 : Nat) % 2 = 0"
    );
    assert!(assembled.allowed_imports.contains("Init"));
    assert!(!assembled.source.contains("namespace ProofMesh.Node_"));

    // Author forging an easier theorem statement MUST be rejected.
    let forged_stmt = r#"{"frozen_statement":"theorem fake : True","imports":["Init"],"kind":"leaf_proof","proof_body":"by trivial"}"#;
    assert!(assemble_v4_lean_delivery("w-1", "leaf_proof", &spec, forged_stmt).is_err());

    // Author smuggling an unapproved import MUST be rejected.
    let forged_imp = r#"{"frozen_statement":"theorem sample_gap_1 : (1000 : Nat) % 2 = 0","imports":["Init","EvilMod"],"kind":"leaf_proof","proof_body":"by decide"}"#;
    assert!(assemble_v4_lean_delivery("w-1", "leaf_proof", &spec, forged_imp).is_err());

    // Work spec without a frozen statement fails closed to None.
    assert_eq!(
        assemble_v4_lean_delivery("w-1", "leaf_proof", &json!({}), valid).unwrap(),
        None
    );

    // Non-leaf delivery kinds skip cleanly.
    assert_eq!(
        assemble_v4_lean_delivery("w-1", "decomposition", &spec, valid).unwrap(),
        None
    );
}

#[test]
fn mathlib_only_filter_matches_pm_draft_server_allowlist() {
    assert!(is_mathlib_only_imports(&BTreeSet::new()));
    assert!(is_mathlib_only_imports(&BTreeSet::from([
        "Mathlib".into(),
        "Mathlib.Data.Nat.Prime".into()
    ])));
    // `pm-draft-server` pins `allowed_imports: ["Mathlib"]`; `Init` and `Std`
    // are NOT in `pm-executor::guard::base_import` and must NOT route there.
    assert!(!is_mathlib_only_imports(&BTreeSet::from(["Init".into()])));
    assert!(!is_mathlib_only_imports(&BTreeSet::from(["Std".into()])));
    assert!(!is_mathlib_only_imports(&BTreeSet::from([
        "Mathlib".into(),
        "ResearchSupport.Defs".into()
    ])));
}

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

#[test]
fn strict_import_allowlist_and_unified_proof_body_frame_guards() {
    // DEC-05 Option A: empty allowlist rejects Mathlib/Main/Statements/Lib.*/New.*/Init/Std.
    let empty = BTreeSet::new();
    for module in [
        "Mathlib",
        "Mathlib.Data.Nat.Basic",
        "Main",
        "Statements",
        "Lib.Helper",
        "New.Lemma",
        "Init",
        "Std",
    ] {
        assert!(
            validate_imports_against_allowlist(&BTreeSet::from([module.into()]), &empty).is_err(),
            "empty allowlist must reject {module}"
        );
    }

    // Explicit `Init` allowlist rejects implicit Mathlib/Main/Statements/Lib.*/New.*.
    let init_only = BTreeSet::from(["Init".to_owned()]);
    assert!(
        validate_imports_against_allowlist(&BTreeSet::from(["Init".into()]), &init_only).is_ok()
    );
    for module in ["Mathlib", "Main", "Statements", "Lib.A", "New.B", "Std"] {
        assert!(
            validate_imports_against_allowlist(&BTreeSet::from([module.into()]), &init_only)
                .is_err(),
            "Init-only allowlist must reject {module}"
        );
    }

    // Explicit `Main` allows Lib.* and New.* but not Mathlib; explicit `ResearchSupport.GRH` allows GRHSource.*.
    let main_only = BTreeSet::from(["Main".to_owned()]);
    assert!(validate_imports_against_allowlist(
        &BTreeSet::from(["Lib.X".into(), "New.Y".into()]),
        &main_only
    )
    .is_ok());
    assert!(
        validate_imports_against_allowlist(&BTreeSet::from(["Mathlib".into()]), &main_only)
            .is_err()
    );

    // C-026: proof_body itself enforces unified frame-stack & scope.rs guards (not only helpers).
    let ctx = LeafVerificationContext {
        node_id: "n-scope".into(),
        task_id: "t-scope".into(),
        statement: "True".into(),
        node_imports: vec!["Mathlib".into()],
        task_imports: vec!["Mathlib".into()],
        allowed_imports: vec!["Mathlib".into()],
        backend: "lean".into(),
        ..Default::default()
    };
    for bad_body in [
        "by trivial; section",
        "section A\nend B",
        "private lemma x : True := trivial",
        "protected lemma x : True := trivial",
        "scoped simp",
        "by exact proofMeshExecutorExpectedType_0",
    ] {
        assert!(
            assemble_leaf_obligation(&ctx, bad_body, "", None).is_err(),
            "expected proof_body rejection for `{bad_body}`"
        );
    }
}

#[test]
fn rejects_root_leaf_goal_helper_and_oversized_single_node() {
    let ctx = LeafVerificationContext {
        node_id: "root".into(),
        task_id: "t-root".into(),
        statement: "theorem demo_root : True".into(),
        node_imports: vec!["Init".into()],
        task_imports: vec!["Init".into()],
        allowed_imports: vec!["Init".into()],
        backend: "lean".into(),
        ..Default::default()
    };
    let err = assemble_leaf_obligation(&ctx, "by exact goal", "lemma goal : True := trivial", None)
        .unwrap_err();
    assert!(
        err.to_string().contains("goal"),
        "expected collision error, got: {err}"
    );

    let near_limit_body = format!("by\n  -- {}\n  trivial", "a".repeat(2 * 1024 * 1024 - 1024));
    let helpers_push_over = format!("-- {}", "b".repeat(2048));
    let over =
        assemble_leaf_obligation(&ctx, &near_limit_body, &helpers_push_over, None).unwrap_err();
    assert!(matches!(over, DomainError::BadRequest(_)));
    assert!(over.to_string().contains("2 MiB"), "got: {over}");
}
