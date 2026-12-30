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
