use super::{
    check_child_statement_attributes, check_multi_file_fragment, check_scoped_fragment,
    contains_placeholder_token, expand_skeleton, visible_lean_source,
};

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
        "def s := f!\"export {1 + 1} instance\"",
        "def c : Char := '\"'\nnamespace Foo\ndef x := 1\nend Foo",
        "def c : Char := '\\\\'\ndef q : Char := '\\''\ndef x' := 1\ndef y' := x' + 1",
        "def «a--b» := 1\ndef «a\"b» := 2\ndef «a/-b» := 3",
        "def «x\"end Node_n1» := 1",
        "theorem factorial_ok (m v : Nat) : m! + v! = m! + v! := rfl",
        "def matrix_trace_ok (A : Nat) := Matrix.trace A",
        "open ProofMesh.Shared\ndef use_shared := ProofMesh.Shared.sharedId 1",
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

    // Multiline `noncomputable\n  section` is rejected aligned with `pm-executor/src/scope.rs`.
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
    .is_err());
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

#[test]
fn multi_file_fragment_allows_balanced_single_line_noncomputable_section_only() {
    for valid in [
        "noncomputable section\ndef x := 1\nend",
        "noncomputable section Foo\ndef x := 1\nend Foo",
        "section Outer\nnoncomputable section\ndef x := 1\nend\nend Outer",
        "noncomputable section\n  A.B\ndef x := 1\nend A.B",
        "noncomputable section\n  def x := 1\nend",
    ] {
        assert!(
            check_multi_file_fragment(valid, "helpers", false).is_ok(),
            "expected multi-file acceptance for:\n{valid}"
        );
    }

    for invalid in [
        // Unclosed / mismatched / trailing tokens / reserved scope names stay rejected.
        "noncomputable section\ndef x := 1",
        "noncomputable section Foo\ndef x := 1\nend Bar",
        "noncomputable section Foo bar\ndef x := 1\nend Foo",
        "noncomputable section def x := 1\nend",
        "noncomputable section ProofMesh\ndef x := 1\nend ProofMesh",
        "noncomputable section\n  A.B\ndef x := 1\nend B",
        "noncomputable section\n  A.B\ndef x := 1\nend",
        // Preceding tokens on the same line or multiline `noncomputable\n  section` stay rejected.
        "private noncomputable section\ndef x := 1\nend",
        "def a := 1 noncomputable section\ndef x := 1\nend",
        "noncomputable\n  section\ndef x := 1\nend",
        "noncomputable\n  section\n A.B\ndef x := 1\nend A.B",
        // `public section` remains rejected.
        "public section\ndef x := 1\nend",
    ] {
        assert!(
            check_multi_file_fragment(invalid, "helpers", false).is_err(),
            "expected multi-file rejection for:\n{invalid}"
        );
    }

    // Single-file mode remains strictly unchanged.
    assert!(
        check_scoped_fragment("noncomputable section\ndef x := 1\nend", "helpers", false).is_err()
    );
    assert!(check_scoped_fragment(
        "noncomputable section Foo\ndef x := 1\nend Foo",
        "helpers",
        false
    )
    .is_err());
}

#[test]
fn backtracking_interpolation_macros_cannot_invert_lexer_or_mask_commands() {
    for (label, code) in [
        (
            "dbg_trace backtracking quote-parity inversion masks export",
            "def a : Nat := dbg_trace \"{\"; 1\nexport Nat (succ)\ndef b : String := \",\"\ndef c : String := \"}\"",
        ),
        (
            "dbg_trace backtracking block-comment inversion masks export",
            "def a : Nat := dbg_trace \"{ /- \"; 1\nexport Nat (succ)\ndef b : String := \"-/ }\"",
        ),
        (
            "dbg_trace backtracking guillemet inversion masks export",
            "def a : Nat := dbg_trace \"{ «\"; 1; export Nat (succ); def b := \"» }\"",
        ),
        (
            "dbg_trace backtracking fake namespace push escapes scope",
            "def a : Nat := dbg_trace \"{\nnamespace Node_n1\n}\"; 1\nend Node_n1",
        ),
        (
            "println! backtracking quote inversion",
            "def p := println! \"{\"\nexport Nat (succ)\ndef b := \",\"\ndef c := \"}\"",
        ),
        (
            "trace[...] backtracking quote inversion",
            "def p := trace[Meta.debug] \"{\"\nexport Nat (succ)\ndef b := \",\"\ndef c := \"}\"",
        ),
        (
            "Macro.trace[...] backtracking quote inversion",
            "def p := Macro.trace[foo] \"{\"\nexport Nat (succ)\ndef b := \",\"\ndef c := \"}\"",
        ),
        (
            "throwErrorAt with non-paren arg cannot smuggle fake namespace",
            "def p := throwErrorAt ⟨x⟩ \"a {\"\nnamespace Node_n1\n\"} b\"\nend Node_n1",
        ),
        (
            "m! import-dependent interpolation quote inversion",
            "def m! (s : String) := s\ndef a := m! \"{\"\nexport Nat (succ)\ndef b := \",\"\ndef c := \"}\"",
        ),
        (
            "v! import-dependent interpolation quote inversion",
            "def v! (s : String) := s\ndef a := v! \"{\"\nexport Nat (succ)\ndef b := \",\"\ndef c := \"}\"",
        ),
        (
            "dotted Foo.s! is a plain function call and must not mask commands",
            "def a := Foo.s! \"{\"\nexport Nat (succ)\ndef b := \",\"\ndef c := \"}\"",
        ),
        (
            "dotted Foo.f! is a plain function call and must not mask commands",
            "def a := Foo.f! \"{\"\nexport Nat (succ)\ndef b := \",\"\ndef c := \"}\"",
        ),
        (
            "bare dbg_trace without braces is rejected in fragments",
            "def a : Nat := dbg_trace \"hello\"; 1",
        ),
        (
            "bare println! without braces is rejected in fragments",
            "def p := println! \"hello\"",
        ),
        (
            "bare reportIssue! is rejected in fragments",
            "def p := reportIssue! \"hello\"",
        ),
    ] {
        assert!(
            check_scoped_fragment(code, "helpers", false).is_err(),
            "expected single-file rejection for {label}:\n{code}"
        );
        assert!(
            check_multi_file_fragment(code, "helpers", false).is_err(),
            "expected multi-file rejection for {label}:\n{code}"
        );
    }

    // Placeholder scanner must also fail closed on backtracking interpolation masking `sorry`.
    let sneaky_sorry =
        "def a : Nat := dbg_trace \"{\"; 1\ntheorem fake : False := by sorry\ndef b := \",\"\ndef c := \"}\"";
    assert!(
        contains_placeholder_token(sneaky_sorry).is_err()
            || contains_placeholder_token(sneaky_sorry).unwrap(),
        "backtracking dbg_trace must never hide sorry from contains_placeholder_token"
    );
}

#[test]
fn tab_column_alignment_and_guillemet_reserved_identifiers_fail_closed() {
    // Lean 4 FileMap counts `\t` as 1 column (not 8): `  Node_n1.A` (col 2) > `\tend` (col 1).
    for (label, code) in [
        (
            "tab-indented end followed by 2-space dotted scope name escapes enclosing scope",
            "namespace A\n\tend\n  Node_n1.A",
        ),
        (
            "tab-indented noncomputable followed by 2-space section bypasses single-file modifier guard",
            "\tnoncomputable\n  section\ndef x := 1\nend",
        ),
        (
            "tab-indented section followed by 2-space dotted scope name desyncs frame stack",
            "\tsection\n  A.B\nend",
        ),
        (
            "guillemet ProofMesh.«Node_n1» bypasses substring check",
            "def x := ProofMesh.«Node_n1».goal",
        ),
        (
            "guillemet «ProofMesh».Node_n1 bypasses substring check",
            "def x := «ProofMesh».Node_n1.goal",
        ),
        (
            "guillemet _root_.ProofMesh.«Contract» is reserved",
            "def x := _root_.ProofMesh.«Contract».proofMeshFrozenContract",
        ),
        (
            "proofMeshFrozenType is reserved",
            "def x := proofMeshFrozenType",
        ),
        (
            "guillemet «proofMeshFrozenType» is reserved",
            "def x := «proofMeshFrozenType»",
        ),
        (
            "proofMeshFrozenContract is reserved",
            "def x := proofMeshFrozenContract",
        ),
        (
            "proofMeshAuditCheckedTarget is reserved",
            "def x := proofMeshAuditCheckedTarget",
        ),
        (
            "PmClosureN1 is reserved",
            "def x := PmClosureN1.closureResult",
        ),
        (
            "PmClosureShared is reserved",
            "def x := PmClosureShared.x",
        ),
        (
            "ProofMeshTask is reserved",
            "def x := ProofMeshTask.Root",
        ),
        (
            "open ProofMesh exposes internal namespaces",
            "open ProofMesh",
        ),
        (
            "declaring into ProofMesh.Shared is reserved",
            "def ProofMesh.Shared.evil : Nat := 1",
        ),
        (
            "namespace PmClosureN1 is reserved",
            "namespace PmClosureN1\nend PmClosureN1",
        ),
        (
            "namespace ProofMeshTask is reserved",
            "namespace ProofMeshTask\nend ProofMeshTask",
        ),
    ] {
        assert!(
            check_scoped_fragment(code, "helpers", false).is_err(),
            "expected single-file rejection for {label}:\n{code}"
        );
        assert!(
            check_multi_file_fragment(code, "helpers", false).is_err(),
            "expected multi-file rejection for {label}:\n{code}"
        );
    }
}

#[test]
fn multi_file_guard_blocks_global_syntax_instances_options_and_attributes() {
    for valid in [
        "local instance : Inhabited Unit := ⟨()⟩",
        "scoped instance : Inhabited Unit := ⟨()⟩",
        "local noncomputable instance : Inhabited Unit := ⟨()⟩",
        "noncomputable scoped instance : Inhabited Unit := ⟨()⟩",
        "@[local instance] def instOk : Inhabited Unit := ⟨()⟩",
        "@[simp, local instance] def instOk2 : Inhabited Unit := ⟨()⟩",
        "by\n  set_option maxHeartbeats 50000 in\n    first | trivial | rfl | simp",
        "def init : Nat := 0\ndef y := List.init [1, 2]",
    ] {
        assert!(
            check_multi_file_fragment(valid, "helpers", false).is_ok(),
            "expected multi-file acceptance for:\n{valid}"
        );
    }

    for invalid in [
        "instance : Inhabited Unit := ⟨()⟩",
        "noncomputable instance : Inhabited Unit := ⟨()⟩",
        "@[instance] def badInst : Inhabited Unit := ⟨()⟩",
        "@[default_instance] def badDefInst : Inhabited Unit := ⟨()⟩",
        "@[init foo] def badInit : Nat := 0",
        "@[csimp] lemma badCsimp : True := trivial",
        "@[coe] def badCoe (x : Nat) : Nat := x",
        "@[tactic myTac] def badTac : Nat := 0",
        "notation \"myplus\" => Nat.add",
        "infix:65 \" +++ \" => Nat.add",
        "infixl:65 \" +++ \" => Nat.add",
        "infixr:65 \" +++ \" => Nat.add",
        "prefix:75 \" !!! \" => Nat.succ",
        "postfix:75 \" !!! \" => Nat.succ",
        "attribute [instance] myDef",
        "attribute [simp] myLemma",
        "set_option debug.skipKernelTC true",
        "set_option autoImplicit true in\ntheorem t : True := trivial",
        "set_option maxHeartbeats 50000",
        "set_option maxHeartbeats 0 in\ntheorem t : True := trivial",
        "set_option maxHeartbeats 999999999 in\ntheorem t : True := trivial",
        "axiom evil : False",
        "def q := `(1 + 1)",
    ] {
        assert!(
            check_multi_file_fragment(invalid, "helpers", false).is_err(),
            "expected multi-file rejection for:\n{invalid}"
        );
    }
}
