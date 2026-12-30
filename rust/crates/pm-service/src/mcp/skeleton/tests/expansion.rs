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

#[test]
fn reserved_proofmesh_segments_are_rejected() {
    for invalid in [
        "namespace ProofMesh\nend ProofMesh",
        "namespace ProofMesh.Foo\nend ProofMesh.Foo",
        "namespace A.ProofMesh\nend A.ProofMesh",
        "namespace A.ProofMesh.B\nend A.ProofMesh.B",
        "section A.ProofMesh\nend A.ProofMesh",
        "namespace «ProofMesh»\nend «ProofMesh»",
        "namespace A.«ProofMesh.Sub»\nend A.«ProofMesh.Sub»",
        "namespace A\nend ProofMesh",
    ] {
        let err = check_scoped_fragment(invalid, "helpers", false)
            .expect_err(&format!(
                "expected reserved identifier rejection:\n{invalid}"
            ))
            .to_string();
        assert!(
            err.contains("reserved ProofMesh identifier"),
            "unexpected error for {invalid:?}: {err:?}"
        );
    }
}
