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

    // Other declaration kinds, guillemets, universe params, and `_root_.goal`
    // must also be rejected on a named root leaf.
    for bad_goal_helper in [
        "structure goal where\n  x : Nat",
        "inductive goal : Prop | mk",
        "class goal where\n  x : Nat",
        "opaque goal : Nat := 0",
        "def «goal» : Nat := 0",
        "def _root_.goal : Nat := 0",
        "theorem goal.{u} : PUnit.{u + 1} = PUnit.{u + 1} := rfl",
    ] {
        let err = assemble_leaf_obligation(&ctx, "by trivial", bad_goal_helper, None).unwrap_err();
        assert!(
            err.to_string().contains("goal"),
            "expected goal collision rejection for `{bad_goal_helper}`, got: {err}"
        );
    }

    // When the root theorem itself is named `goal`, whole-task merge reserves
    // `theorem pmResult`, so helpers must not declare `pmResult`.
    let goal_root_ctx = LeafVerificationContext {
        statement: "theorem goal : True".into(),
        ..ctx.clone()
    };
    for bad_pm_result in [
        "def pmResult : Nat := 0",
        "structure pmResult where\n  x : Nat",
        "lemma «pmResult» : True := trivial",
    ] {
        let err = assemble_leaf_obligation(&goal_root_ctx, "by trivial", bad_pm_result, None)
            .unwrap_err();
        assert!(
            err.to_string().contains("pmResult"),
            "expected pmResult collision rejection for `{bad_pm_result}`, got: {err}"
        );
    }

    let near_limit_body = format!("by\n  -- {}\n  trivial", "a".repeat(2 * 1024 * 1024 - 1024));
    let helpers_push_over = format!("-- {}", "b".repeat(2048));
    let over =
        assemble_leaf_obligation(&ctx, &near_limit_body, &helpers_push_over, None).unwrap_err();
    assert!(matches!(over, DomainError::BadRequest(_)));
    assert!(over.to_string().contains("2 MiB"), "got: {over}");
}
