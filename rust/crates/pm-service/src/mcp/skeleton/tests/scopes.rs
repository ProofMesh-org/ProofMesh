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
            "unclosed section/namespace block",
        ),
        (
            "single anonymous end leaves outer namespace open",
            "namespace A.B\ndef x := 1\nend",
            "unclosed section/namespace block",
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
            "unclosed section/namespace block",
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
fn sections_enforce_matching_scopes_and_reject_executor_unsafe_modifiers() {
    for valid in [
        "section\ndef x := 1\nend",
        "section\n  def x := 1\nend",
        "section\ndef x := 1\nend\ntheorem foo : True := trivial",
        "section Foo\ndef x := 1\nend Foo",
        "section A.B\ndef x := 1\nend A.B",
        "section A.B\ndef x := 1\nend B\nend A",
        "namespace A\nsection B\ndef x := 1\nend A.B",
        "section\n  local instance : Inhabited Unit := ⟨()⟩\nend",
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
        "noncomputable section\ndef x := 1\nend",
        "noncomputable section Foo\ndef x := 1\nend Foo",
        "noncomputable section\n  A.B\ndef x := 1\nend B",
        "public section\ndef x := 1\nend",
        "namespace A\nsection\ndef x := 1\nend A",
        "mutual\ndef a := 1\nend",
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
