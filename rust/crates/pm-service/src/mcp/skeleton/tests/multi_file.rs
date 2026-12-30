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
