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
