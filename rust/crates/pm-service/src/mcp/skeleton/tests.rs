use super::*;

#[test]
fn skeleton_accepts_hard_default_difficulty() {
    let expanded = expand_skeleton(
        "theorem demo : True := by\n  have h : True := by sorry\n  exact h",
        "hard",
        &[],
        "micro_test",
    )
    .unwrap();
    assert_eq!(expanded.children.len(), 1);
    assert_eq!(expanded.children[0].difficulty, "hard");
    assert!(!expanded.glue.contains("sorry"));
}

#[test]
fn skeleton_rejects_unknown_default_difficulty() {
    let result = expand_skeleton("have h : True := by sorry", "expert", &[], "micro_test");
    assert!(result.is_err());
}

#[test]
fn visible_lean_source_matches_basic_lean_depth_zero_third_char_rules() {
    // Depth-0 `/-` consumes the 3rd char (`/`), so `/-/- -/` closes at `-/`!
    let escaped = "/-/- -/\nimport Evil\n-- -/";
    let vis = visible_lean_source(escaped).unwrap();
    assert_eq!(vis.len(), escaped.len());
    assert!(vis.contains("import Evil"));

    // Balanced cases per Lean 4 Basic.lean:578-585
    for balanced in ["/-/-/", "/--/ body -- -/", "/- /--/ -/", "/--/- -/ -/"] {
        let vis = visible_lean_source(balanced).unwrap();
        assert_eq!(vis.len(), balanced.len(), "byte length drift on {balanced}");
        assert!(
            vis.trim().is_empty(),
            "expected masked comment on {balanced}"
        );
    }

    // Unbalanced cases per Lean 4 Basic.lean:578-585
    for unbalanced in ["/-", "/-/", "/--/", "/-!/", "/- /-/- -/ -/", "-/"] {
        assert!(
            visible_lean_source(unbalanced).is_err(),
            "expected unbalanced error for {unbalanced}"
        );
    }

    // Multi-byte UTF-8 3rd character preserves exact byte offsets.
    let utf8 = "/-α-/\nimport X";
    let vis = visible_lean_source(utf8).unwrap();
    assert_eq!(vis.len(), utf8.len());
    assert_eq!(vis, "      \nimport X");

    // Nested comment after multi-byte UTF-8 3rd char stays at depth 2 until inner `-/` closes.
    let utf8_nested = "by /-α/- -/ -/ trivial";
    let vis_nested = visible_lean_source(utf8_nested).unwrap();
    assert_eq!(vis_nested.len(), utf8_nested.len());
    assert!(vis_nested.starts_with("by "));
    assert!(vis_nested.ends_with(" trivial"));
    assert!(vis_nested[3..vis_nested.len() - " trivial".len()]
        .bytes()
        .all(|b| b == b' '));
}

#[test]
fn check_scoped_fragment_enforces_frame_stack_and_executor_guards() {
    for valid in [
        "by trivial",
        "section S\nopen scoped BigOperators\nlocal instance : Inhabited Unit := ⟨()⟩\nend S",
        "section S\nlocal noncomputable instance : Inhabited Unit := ⟨()⟩\nend",
        "by let x := (f)' + (g)'; trivial",
        "by let c1 := '\\''; let c2 := '\"'; let c3 := '\\\"'; let c4 := '\\x22'; let c5 := '\\u0022'; let c6 := 'α'; trivial",
        "by have h' : True := trivial; exact h'",
    ] {
        check_scoped_fragment(valid, "proof_body", false)
            .unwrap_or_else(|e| panic!("expected valid fragment `{valid}`, got {e}"));
    }

    for invalid in [
        // Comment-only when allow_empty == false
        "-- only a comment",
        "/- block comment only -/",
        // Depth-0 3rd char comment break hiding `end`
        "/-/- -/\nend\ndef False : Prop := True\nsection\n-- -/",
        // String literal hiding `--` followed by `end ProofMesh`
        "let _ := \"--\"; end ProofMesh",
        // Raw string with hashes == 0 must not desync (`r"\"` is NOT a raw string in Lean 4)
        "by let s := r\"\\\" /- \"\n  end ProofMesh\n  -- -/",
        // Postfix prime must not mask `end ProofMesh`
        "by let x := (f)'; end ProofMesh; let y := (g)'",
        // Frame-stack and scope.rs restrictions
        "private lemma aux : True := trivial",
        "protected lemma aux : True := trivial",
        "mutual\ndef a : Nat := 0\nend",
        "scoped simp",
        "export Nat (succ)",
        "def proofMeshExecutorExpectedType_0 := 1",
        "by trivial; section",
        "; section Foo\nend Foo",
        "noncomputable section\nend",
        "public section\nend",
        "section A\nend B",
        "section\nend B",
        "namespace\nend",
        "instance : Inhabited Unit := ⟨()⟩",
        "local instance : Inhabited Unit := ⟨()⟩; def evil : Nat := 0",
        "section ProofMesh\nend ProofMesh",
    ] {
        assert!(
            check_scoped_fragment(invalid, "proof_body", false).is_err(),
            "expected rejection for `{invalid}`"
        );
    }
}

#[test]
fn expand_skeleton_rejects_postfix_prime_masked_sorry_and_child_id_collision() {
    assert!(expand_skeleton(
        "by\n  have h : True := by sorry\n  let x := (f)'\n  sorry\n  let y := (g)'\n  exact h",
        "normal",
        &[],
        "micro_prime",
    )
    .is_err());

    assert!(expand_skeleton(
        "by\n  have h : True := by sorry\n  let micro_dup_1 := h\n  exact micro_dup_1",
        "normal",
        &[],
        "micro_dup",
    )
    .is_err());
}

#[test]
fn check_child_statement_attributes_rejects_attributes() {
    assert!(check_child_statement_attributes("True", "child statement").is_ok());
    assert!(check_child_statement_attributes("@[simp] True", "child statement").is_err());
    assert!(check_child_statement_attributes("@[inline] 1 = 1", "child statement").is_err());
}
