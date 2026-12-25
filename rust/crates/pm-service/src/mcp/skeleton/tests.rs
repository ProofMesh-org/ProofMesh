use super::{check_scoped_fragment, expand_skeleton};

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
fn dotted_namespace_balanced_forms_are_accepted() {
    for valid in [
        "namespace A.B\ndef x := 1\nend B\nend A",
        "namespace A.B\ndef x := 1\nend A.B",
        "namespace A.B\ndef x := 1\nend\nend",
        "namespace A\nnamespace B\ndef x := 1\nend A.B",
        "namespace A.B.C\ndef x := 1\nend C\nend A.B",
        "namespace α.β\ndef x := 1\nend β\nend α",
        "namespace a!.b?\ndef x := 1\nend a!.b?",
        "namespace A.def\ndef x := 1\nend A.def",
        "namespace «A.B»\ndef x := 1\nend «A.B»",
        "namespace «A»\ndef x := 1\nend A",
        "namespace\n  A.B\ndef x := 1\nend\n  A.B",
    ] {
        assert!(
            check_scoped_fragment(valid, "helpers", false).is_ok(),
            "expected acceptance for:\n{valid}"
        );
    }
}

#[test]
fn dotted_namespace_unclosed_and_overclosing_are_rejected() {
    for (label, code, expected_err) in [
        (
            "partial close leaves outer namespace open",
            "namespace A.B\ndef x := 1\nend B",
            "unclosed section/namespace/mutual block",
        ),
        (
            "single anonymous end leaves outer namespace open",
            "namespace A.B\ndef x := 1\nend",
            "unclosed section/namespace/mutual block",
        ),
        (
            "over-closing dotted end escapes enclosing scope",
            "namespace A\nend A.B",
            "unbalanced 'end' escapes enclosing scope",
        ),
        (
            "over-closing dotted end with matching inner name escapes enclosing scope",
            "namespace B\nend A.B",
            "unbalanced 'end' escapes enclosing scope",
        ),
        (
            "reversed segment order mismatches stack",
            "namespace A.B\ndef x := 1\nend B.A",
            "mismatched 'end' scope name",
        ),
        (
            "indented multiline namespace partial close leaves outer open",
            "namespace\n  A.B\ndef x := 1\nend B",
            "unclosed section/namespace/mutual block",
        ),
        (
            "indented multiline dotted end over-closes scope",
            "namespace A\ndef x := 1\nend\n  A.B",
            "unbalanced 'end' escapes enclosing scope",
        ),
        (
            "atomic guillemet namespace cannot be partially closed",
            "namespace «A.B»\ndef x := 1\nend B",
            "mismatched 'end' scope name",
        ),
    ] {
        let err = check_scoped_fragment(code, "helpers", false)
            .expect_err(&format!("expected rejection for {label}:\n{code}"))
            .to_string();
        assert!(
            err.contains(expected_err),
            "unexpected error for {label}: got {err:?}, expected substring {expected_err:?}"
        );
    }
}

#[test]
fn malformed_scope_names_are_rejected() {
    for invalid in [
        "namespace\nend",
        "namespace",
        "namespace .A\nend .A",
        "namespace A.\nend A.",
        "namespace A..B\nend A..B",
        "namespace _\nend _",
        "namespace 123\nend 123",
        "namespace def\nend",
        "namespace A.B\nend .B\nend A",
        "namespace A.B\nend A..B",
        "section .A\nend",
        "section A..\nend",
    ] {
        assert!(
            check_scoped_fragment(invalid, "helpers", false).is_err(),
            "expected rejection for malformed scope:\n{invalid}"
        );
    }
}

#[test]
fn sections_and_mutual_blocks_enforce_matching_scopes() {
    for valid in [
        "section\ndef x := 1\nend",
        "section\n  def x := 1\nend",
        "section\ndef x := 1\nend\ntheorem foo : True := trivial",
        "section Foo\ndef x := 1\nend Foo",
        "section A.B\ndef x := 1\nend A.B",
        "section A.B\ndef x := 1\nend B\nend A",
        "namespace A\nsection B\ndef x := 1\nend A.B",
        "noncomputable section\ndef x := 1\nend",
        "noncomputable section Foo\ndef x := 1\nend Foo",
        "public section\ndef x := 1\nend",
        "section\n  local instance : Inhabited Unit := ⟨()⟩\nend",
        "mutual\ndef a := 1\nend",
    ] {
        assert!(
            check_scoped_fragment(valid, "helpers", false).is_ok(),
            "expected acceptance for:\n{valid}"
        );
    }

    for invalid in [
        "section Foo\ndef x := 1\nend Bar",
        "section\ndef x := 1\nend Foo",
        "section A.B\ndef x := 1\nend B",
        "noncomputable section\n  A.B\ndef x := 1\nend B",
        "namespace A\nsection\ndef x := 1\nend A",
        "mutual\ndef a := 1\nend Foo",
        "section\n  export Foo (bar)\nend",
        "section\n  instance : Inhabited Unit := ⟨()⟩\nend",
    ] {
        assert!(
            check_scoped_fragment(invalid, "helpers", false).is_err(),
            "expected rejection for:\n{invalid}"
        );
    }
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
