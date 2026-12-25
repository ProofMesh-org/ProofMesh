use super::{check_scoped_fragment, expand_skeleton, visible_lean_source};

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

#[test]
fn string_and_raw_string_literals_cannot_forge_or_mask_scopes() {
    for (label, code) in [
        (
            "multiline plain string cannot push fake namespace for real end",
            "def s := \"\nnamespace Node_n1\n\"\nend Node_n1",
        ),
        (
            "raw string cannot push fake namespace for real end",
            "def s := r#\"\nnamespace Foo\n\"#\nend Foo",
        ),
        (
            "double-hash raw string cannot push fake namespace for real end",
            "def s := r##\"\nnamespace Foo\n\"##\nend Foo",
        ),
        (
            "raw string without hashes treats backslash-quote as closing quote",
            "def s := r\"\\\"\nend Foo",
        ),
        (
            "interpolated s! string nested quote cannot push fake namespace",
            "def s := s!\"a {\"\nnamespace Node_n1\n\"} b\"\nend Node_n1",
        ),
        (
            "interpolated s! string with space before quote cannot push fake namespace",
            "def s := s! \"a {\"\nnamespace Node_n1\n\"} b\"\nend Node_n1",
        ),
        (
            "dbg_trace interpolated string nested quote cannot push fake namespace",
            "def s : Nat := dbg_trace \"a {\"\nnamespace Node_n1\n\"} b\"; 1\nend Node_n1",
        ),
        (
            "println! interpolated string nested quote cannot push fake namespace",
            "def p1 : IO Unit := println!\"a {\"\nnamespace Node_n1\n\"} b\"\nend Node_n1\ndef escaped := 1\nnamespace Node_n1\ndef p2 : IO Unit := println!\"a {\"\nend Node_n1\n\"} b\"",
        ),
        (
            "Macro.trace[...] interpolated string nested quote cannot push fake namespace",
            "def p1 := Macro.trace[foo] \"a {\"\nnamespace Node_n1\n\"} b\"\nend Node_n1\ndef escaped := 1\nnamespace Node_n1\ndef p2 := Macro.trace[foo] \"a {\"\nend Node_n1\n\"} b\"",
        ),
        (
            "trace[...] interpolated string nested quote cannot push fake namespace",
            "def p1 := trace[Meta.debug] \"a {\"\nnamespace Node_n1\n\"} b\"\nend Node_n1",
        ),
        (
            "trace_goal[...] interpolated string nested quote cannot push fake namespace",
            "def p1 := trace_goal[grind] \"a {\"\nnamespace Node_n1\n\"} b\"\nend Node_n1",
        ),
        (
            "throwError / throwErrorAt / throwNamedError interpolated strings cannot push fake namespace",
            "def p1 := throwErrorAt (getRef) \"a {\"\nnamespace Node_n1\n\"} b\"\nend Node_n1",
        ),
        (
            "throwNamedErrorAt interpolated string cannot push fake namespace",
            "def p1 := throwNamedErrorAt ref lean.err \"a {\"\nnamespace Node_n1\n\"} b\"\nend Node_n1",
        ),
        (
            "println! interpolation block does not mask forbidden export",
            "def p : IO Unit := println!\"val = { export Nat (succ) }\"",
        ),
        (
            "Macro.trace[...] interpolation block does not mask forbidden global instance",
            "def p := Macro.trace[foo] \"val = { instance : Inhabited Unit := ⟨()⟩ }\"",
        ),
        (
            "multiline guillemet identifier cannot smuggle fake namespace",
            "def «x\nnamespace Node_n1\n» := 1\nend Node_n1\ndef escaped := 1\nnamespace Node_n1\ndef «y\nend Node_n1\n» := 2",
        ),
        (
            "guillemet containing quote cannot smuggle fake namespace",
            "def «x\"namespace Node_n1» := 1\nend Node_n1",
        ),
        (
            "line comment marker inside string does not mask subsequent end",
            "def s := \"--\"; end",
        ),
        (
            "block comment opener inside string does not mask subsequent export",
            "def s := \"/-\"\nexport Nat (succ)",
        ),
        (
            "block comment opener inside string does not mask subsequent global instance",
            "def s := \"/-\"\ninstance : Inhabited Unit := ⟨()⟩",
        ),
        (
            "escaped quote inside string does not prematurely close string",
            "def s := \"hello \\\" \nnamespace Node_n1\n\"\nend Node_n1",
        ),
        ("unclosed plain string literal", "def s := \"unclosed"),
        (
            "unclosed trailing backslash string literal",
            "def s := \"abc\\",
        ),
        ("unclosed raw string literal", "def s := r#\"unclosed"),
        (
            "unclosed interpolated string literal",
            "def s := s!\"unclosed {1}",
        ),
        (
            "unclosed interpolation brace in s! string",
            "def s := s!\"unclosed {1\"",
        ),
        ("unclosed guillemet identifier", "def «unclosed := 1"),
    ] {
        assert!(
            check_scoped_fragment(code, "helpers", false).is_err(),
            "expected rejection for {label}:\n{code}"
        );
    }
}

#[test]
fn keywords_and_comment_markers_inside_strings_do_not_false_positive() {
    for valid in [
        "def s := \"export\"",
        "def s := \"instance\"",
        "def s := \"namespace Foo\"",
        "def s := \"end Foo\"",
        "def s := \"-- not a comment\"",
        "def s := \"/- not a comment\"",
        "def s := \"-/ not an orphan\"",
        "def s := \"escaped \\\" quote and \\\\ backslash\"",
        "def s := r#\"export instance namespace Foo /- --\"#",
        "def s := s!\"export {1 + 1} instance { \"namespace Fake\" }\"",
        "def c : Char := '\"'\nnamespace Foo\ndef x := 1\nend Foo",
        "def c : Char := '\\\\'\ndef q : Char := '\\''\ndef x' := 1\ndef y' := x' + 1",
        "def «a--b» := 1\ndef «a\"b» := 2\ndef «a/-b» := 3",
        "def «x\"end Node_n1» := 1",
        "def p : IO Unit := println!\"export {1 + 1} instance\"",
        "def p := Macro.trace[foo] \"namespace Fake {1 + 1}\"",
    ] {
        assert!(
            check_scoped_fragment(valid, "helpers", false).is_ok(),
            "expected acceptance for:\n{valid}"
        );
    }
}

#[test]
fn unicode_comment_preserves_check_col_gt_alignment() {
    // `/- 中文 -/ end` puts `end` at Lean character column 9; 10 spaces > 9.
    assert!(
        check_scoped_fragment("namespace A\n/- 中文 -/ end\n          A", "helpers", false).is_ok()
    );
    // 10 spaces > col 9 parses `end A.B` and rejects scope escape!
    let err = check_scoped_fragment(
        "namespace A\n/- 中文 -/ end\n          A.B",
        "helpers",
        false,
    )
    .expect_err("expected Unicode-comment column alignment to detect end A.B escape")
    .to_string();
    assert!(
        err.contains("unbalanced 'end' escapes enclosing scope"),
        "{err}"
    );

    // `/- 😀 -/ end` puts `end` at Lean character column 8; 9 spaces > 8.
    assert!(
        check_scoped_fragment("namespace A\n/- 😀 -/ end\n         A.B", "helpers", false,)
            .is_err()
    );

    // Multiline `noncomputable\n  section\n A.B` resolves against `noncomputable` (col 0).
    assert!(check_scoped_fragment(
        "noncomputable\n  section\n A.B\ndef x := 1\nend B",
        "helpers",
        false,
    )
    .is_err());
    assert!(check_scoped_fragment(
        "noncomputable\n  section\n A.B\ndef x := 1\nend A.B",
        "helpers",
        false,
    )
    .is_ok());
}

#[test]
fn visible_lean_source_preserves_byte_offsets_and_statement_strings() {
    // Byte offsets remain exact for `expand_skeleton` even with Unicode comments.
    let expanded = expand_skeleton(
        "-- 中文注释\ntheorem demo : True := by\n  /- αβγ -/ have h : True := by sorry\n  exact h",
        "normal",
        &[],
        "micro_utf8",
    )
    .unwrap();
    assert_eq!(expanded.children.len(), 1);
    assert!(expanded.glue.contains("exact micro_utf8_1"));
    assert!(!expanded.glue.contains("sorry"));

    // String literals (including comment delimiters inside them) stay intact for
    // `normalize_statement`.
    let stmt = "theorem s : \"-- /-\".length = 5 -- trailing comment";
    let visible = visible_lean_source(stmt).unwrap();
    assert_eq!(visible.len(), stmt.len());
    assert!(visible.starts_with("theorem s : \"-- /-\".length = 5 "));
    assert!(!visible.contains("trailing"));
}
